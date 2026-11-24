mod common;

use std::time::Duration;

use common::{Device, admin};
use syncret_net::fake::FakeNet;
use syncret_net::pair;
use syncret_net::vault::{self, MEMBERS};
use syncret_net::{Error, Ticket, now_ms};

fn ids(device: &Device) -> Vec<syncret_core::Hash> {
    vault::history(&device.node.meta())
        .unwrap()
        .iter()
        .map(|v| v.id())
        .collect()
}

#[tokio::test]
async fn a_fresh_device_redeems_a_ticket_and_gets_the_vault() {
    let net = FakeNet::new();
    let (pc, host) = admin(&net);
    let laptop = Device::new(&net);
    let joined = laptop.join(&pc.ticket(true), "laptop").await.unwrap();
    assert_eq!(joined.id(), host.vault().id());
    assert!(joined.members().is_admin(&laptop.node.id()));
    assert!(host.is_member(&laptop.node.id()));
    assert_eq!(ids(&laptop), ids(&pc));
    assert_eq!(
        laptop.node.heads(MEMBERS).unwrap(),
        pc.node.heads(MEMBERS).unwrap()
    );
    // the joined vault reloads from the store
    let reloaded = vault::load(&laptop.node.meta()).unwrap().unwrap();
    assert_eq!(reloaded.members(), host.vault().members());
}

#[tokio::test]
async fn a_plain_ticket_adds_a_member_that_is_not_an_admin() {
    let net = FakeNet::new();
    let (pc, host) = admin(&net);
    let phone = Device::new(&net);
    phone.join(&pc.ticket(false), "phone").await.unwrap();
    assert!(host.is_member(&phone.node.id()));
    assert!(!host.vault().members().is_admin(&phone.node.id()));
    // and so cannot issue tickets
    let refused = pair::issue(
        &mut phone.node.meta(),
        phone.node.id(),
        vec![],
        false,
        now_ms(),
        pair::TICKET_TTL,
    );
    assert!(matches!(refused, Err(Error::Refused(_))));
}

#[tokio::test]
async fn an_expired_ticket_is_refused_on_both_sides() {
    let net = FakeNet::new();
    let (pc, host) = admin(&net);
    let ticket = pair::issue(
        &mut pc.node.meta(),
        pc.node.id(),
        vec![],
        false,
        now_ms(),
        Duration::ZERO,
    )
    .unwrap();
    let late = Device::new(&net);
    assert!(matches!(
        late.join(&ticket, "late").await,
        Err(Error::Refused(_))
    ));
    // a joiner whose clock is behind still meets the check of the admin
    let behind = pair::join(
        &late.node,
        late.transport.as_ref(),
        &ticket,
        "late",
        common::TIMEOUT,
        0,
    )
    .await;
    assert!(matches!(behind, Err(Error::Refused(why)) if why.contains("expired")));
    assert!(!host.is_member(&late.node.id()));
}

#[tokio::test]
async fn a_ticket_works_once() {
    let net = FakeNet::new();
    let (pc, host) = admin(&net);
    let ticket = pc.ticket(false);
    Device::new(&net).join(&ticket, "first").await.unwrap();
    let second = Device::new(&net);
    assert!(matches!(
        second.join(&ticket, "second").await,
        Err(Error::Refused(_))
    ));
    assert!(!host.is_member(&second.node.id()));
}

#[tokio::test]
async fn an_altered_or_wrong_secret_is_refused() {
    let net = FakeNet::new();
    let (pc, host) = admin(&net);
    let ticket = pc.ticket(false);
    let mut text = ticket.encode();
    let last = text.pop().unwrap();
    text.push(if last == 'a' { 'b' } else { 'a' });
    assert!(Ticket::decode(&text).is_err());
    let guesser = Device::new(&net);
    let wrong = Ticket {
        secret: [7; 32],
        ..ticket.clone()
    };
    assert!(matches!(
        guesser.join(&wrong, "guess").await,
        Err(Error::Refused(_))
    ));
    let other_vault = Ticket {
        vault: syncret_core::Hash([9; 32]),
        ..ticket
    };
    assert!(matches!(
        guesser.join(&other_vault, "guess").await,
        Err(Error::Refused(_))
    ));
    assert!(!host.is_member(&guesser.node.id()));
}

#[tokio::test]
async fn a_member_that_is_not_an_admin_cannot_sign_anyone_in() {
    let net = FakeNet::new();
    let (pc, _host) = admin(&net);
    let phone = Device::new(&net);
    phone.join(&pc.ticket(false), "phone").await.unwrap();
    let phone_host = phone.serve();
    // a ticket forged straight into the store of the phone
    let secret = [5; 32];
    phone
        .node
        .meta()
        .add_ticket(&syncret_core::Hash::of(&secret), u64::MAX, true)
        .unwrap();
    let forged = Ticket {
        vault: phone_host.vault().id(),
        admin: phone.node.id(),
        addrs: vec![],
        secret,
        expires_ms: u64::MAX,
    };
    let intruder = Device::new(&net);
    assert!(matches!(
        intruder.join(&forged, "intruder").await,
        Err(Error::Refused(_))
    ));
    assert!(!phone_host.is_member(&intruder.node.id()));
}

#[tokio::test]
async fn joining_twice_or_after_init_is_refused() {
    let net = FakeNet::new();
    let (pc, _host) = admin(&net);
    let laptop = Device::new(&net);
    laptop.join(&pc.ticket(false), "laptop").await.unwrap();
    assert!(matches!(
        laptop.join(&pc.ticket(false), "again").await,
        Err(Error::Refused(_))
    ));
    assert!(vault::init(&laptop.node, "again").is_err());
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_admin_times_out() {
    let net = FakeNet::new();
    let (pc, _host) = admin(&net);
    let ticket = pc.ticket(false);
    let laptop = Device::new(&net);
    net.cut(pc.node.id(), laptop.node.id());
    assert!(matches!(
        laptop.join(&ticket, "laptop").await,
        Err(Error::Timeout)
    ));
}
