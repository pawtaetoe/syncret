use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use syncret_core::{Hash, NodeId, NodeKey, Timestamp, Version};
use syncret_engine::Node;
use syncret_store::Meta;

use crate::Error;

// the setting naming the vault this node belongs to
const VAULT_SETTING: &str = "vault";

// the item holding who belongs to the vault
pub const MEMBERS: &str = "vault:members";

// one device in the vault
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub node: NodeId,
    pub name: String,
    pub admin: bool,
    // the clock reading of the version that revoked it
    pub revoked: Option<Timestamp>,
}

// a member list, merged as a union where any revocation wins
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Members(BTreeMap<NodeId, Member>);

impl Members {
    // canonical bytes, members in node order
    pub fn encode(&self) -> Vec<u8> {
        let list: Vec<&Member> = self.0.values().collect();
        postcard::to_stdvec(&list).expect("member list encodes")
    }

    // refuses anything encode would not have written
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let list: Vec<Member> = postcard::from_bytes(bytes)?;
        let members = Self(list.into_iter().map(|m| (m.node, m)).collect());
        if members.encode() != bytes {
            return Err(Error::Refused("member list is not canonical".into()));
        }
        Ok(members)
    }

    pub fn get(&self, node: &NodeId) -> Option<&Member> {
        self.0.get(node)
    }

    // members not revoked
    pub fn active(&self) -> impl Iterator<Item = &Member> {
        self.0.values().filter(|m| m.revoked.is_none())
    }

    pub fn all(&self) -> impl Iterator<Item = &Member> {
        self.0.values()
    }

    pub fn is_admin(&self, node: &NodeId) -> bool {
        self.get(node)
            .is_some_and(|m| m.admin && m.revoked.is_none())
    }

    // whether node was a member and not yet revoked at clock reading at
    pub fn may_author(&self, node: &NodeId, at: Timestamp) -> bool {
        self.get(node)
            .is_some_and(|m| m.revoked.is_none_or(|revoked| at < revoked))
    }

    pub fn add(&mut self, node: NodeId, name: &str, admin: bool) {
        self.0.entry(node).or_insert(Member {
            node,
            name: name.to_owned(),
            admin,
            revoked: None,
        });
    }

    pub fn revoke(&mut self, node: &NodeId, at: Timestamp) {
        if let Some(m) = self.0.get_mut(node) {
            m.revoked = Some(m.revoked.map_or(at, |r| r.min(at)));
        }
    }

    // union with other, the same on every node whatever the order
    pub fn merge(&mut self, other: &Members) {
        for theirs in other.0.values() {
            match self.0.get_mut(&theirs.node) {
                None => {
                    self.0.insert(theirs.node, theirs.clone());
                }
                Some(ours) => {
                    ours.admin |= theirs.admin;
                    if theirs.name < ours.name {
                        ours.name.clone_from(&theirs.name);
                    }
                    ours.revoked = match (ours.revoked, theirs.revoked) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                }
            }
        }
    }
}

// the first version of a vault, naming its author as the only admin
pub fn genesis(key: &NodeKey, name: &str, hlc: Timestamp) -> Version {
    let mut members = Members::default();
    members.add(key.id(), name, true);
    signed(key, Vec::new(), &members, hlc)
}

// a membership version by an admin over the given heads
pub fn signed(key: &NodeKey, parents: Vec<Hash>, members: &Members, hlc: Timestamp) -> Version {
    let meta = members.encode();
    Version::new(key, MEMBERS, parents, Hash::of(&meta), hlc, meta)
}

// the vault id and every membership version admitted so far
#[derive(Clone)]
pub struct Vault {
    id: Hash,
    lists: HashMap<Hash, Members>,
    members: Members,
}

impl Vault {
    pub fn new(id: Hash) -> Self {
        Self {
            id,
            lists: HashMap::new(),
            members: Members::default(),
        }
    }

    // a vault rebuilt from membership versions in any order
    pub fn load(id: Hash, versions: Vec<Version>) -> Result<Self, Error> {
        let mut vault = Self::new(id);
        for version in parents_first(versions)? {
            vault.admit(&version)?;
        }
        Ok(vault)
    }

    pub fn id(&self) -> Hash {
        self.id
    }

    // the membership after every admitted version
    pub fn members(&self) -> &Members {
        &self.members
    }

    pub fn has(&self, id: &Hash) -> bool {
        self.lists.contains_key(id)
    }

    // checks a membership version against its parents and adds it, true when new
    pub fn admit(&mut self, version: &Version) -> Result<bool, Error> {
        let id = version.id();
        if self.lists.contains_key(&id) {
            return Ok(false);
        }
        version.verify()?;
        if version.item != MEMBERS {
            return Err(Error::Refused(format!(
                "{} is not membership",
                version.item
            )));
        }
        if version.content != Hash::of(&version.meta) {
            return Err(Error::Refused("membership content does not match".into()));
        }
        let list = Members::decode(&version.meta)?;
        if version.parents.is_empty() {
            self.check_genesis(version, id, &list)?;
        } else {
            self.check_change(version, &list)?;
        }
        self.members.merge(&list);
        self.lists.insert(id, list);
        Ok(true)
    }

    fn check_genesis(&self, version: &Version, id: Hash, list: &Members) -> Result<(), Error> {
        if id != self.id {
            return Err(Error::Refused("a second genesis for this vault".into()));
        }
        let only_admin = list.0.len() == 1 && list.is_admin(&version.author);
        if !only_admin {
            return Err(Error::Refused(
                "genesis must name its author as admin".into(),
            ));
        }
        Ok(())
    }

    // the author is an admin before the change and new revocations carry its clock reading
    fn check_change(&self, version: &Version, list: &Members) -> Result<(), Error> {
        let mut before = Members::default();
        for parent in &version.parents {
            let parent = self
                .lists
                .get(parent)
                .ok_or_else(|| Error::Refused(format!("membership parent {parent} unknown")))?;
            before.merge(parent);
        }
        // merged lists of the parents hold everything earlier, as lists only grow
        if !before.is_admin(&version.author) {
            return Err(Error::Refused("only an admin may change membership".into()));
        }
        for member in list.all() {
            let earlier = before.get(&member.node).and_then(|m| m.revoked);
            if let Some(revoked) = member.revoked
                && earlier != Some(revoked)
                && revoked != version.hlc
            {
                return Err(Error::Refused(
                    "a revocation must carry its own clock".into(),
                ));
            }
        }
        Ok(())
    }

    // whether a version of an ordinary item may be stored
    pub fn check_author(&self, version: &Version) -> Result<(), Error> {
        if self.members.may_author(&version.author, version.hlc) {
            Ok(())
        } else {
            Err(Error::Refused(format!(
                "{:?} is not a member at that time",
                version.author
            )))
        }
    }
}

// versions ordered so each comes after its parents among them
pub fn parents_first(versions: Vec<Version>) -> Result<Vec<Version>, Error> {
    let ids: std::collections::HashSet<Hash> = versions.iter().map(Version::id).collect();
    let mut placed = std::collections::HashSet::new();
    let mut ordered = Vec::with_capacity(versions.len());
    let mut waiting = versions;
    while !waiting.is_empty() {
        let before = waiting.len();
        let mut later = Vec::new();
        for version in waiting {
            let ready = version
                .parents
                .iter()
                .all(|p| placed.contains(p) || !ids.contains(p));
            if ready {
                placed.insert(version.id());
                ordered.push(version);
            } else {
                later.push(version);
            }
        }
        if later.len() == before {
            return Err(Error::Refused("versions form a cycle".into()));
        }
        waiting = later;
    }
    Ok(ordered)
}

// starts a vault on this node with it as the only admin
pub fn init(node: &Node, name: &str) -> Result<Hash, Error> {
    if node.meta().setting(VAULT_SETTING)?.is_some() {
        return Err(Error::Refused("this node is already in a vault".into()));
    }
    let mut members = Members::default();
    members.add(node.id(), name, true);
    let meta = members.encode();
    let first = node.sign(MEMBERS, Vec::new(), Hash::of(&meta), meta);
    Vault::new(first.id()).admit(&first)?;
    node.insert(&first)?;
    save_id(node, first.id())?;
    Ok(first.id())
}

pub(crate) fn save_id(node: &Node, id: Hash) -> Result<(), Error> {
    Ok(node.meta().set_setting(VAULT_SETTING, &id.0)?)
}

// checks a membership version, stores it and only then counts it in the vault
pub(crate) fn store(node: &Node, vault: &mut Vault, version: &Version) -> Result<bool, Error> {
    let mut next = vault.clone();
    if !next.admit(version)? {
        return Ok(false);
    }
    node.insert(version)?;
    *vault = next;
    Ok(true)
}

// every stored membership version, parents first
pub fn history(meta: &Meta) -> Result<Vec<Version>, Error> {
    let mut ids = std::collections::HashSet::new();
    for head in meta.heads(MEMBERS)? {
        ids.extend(meta.ancestors(&head.id())?);
    }
    let versions = ids
        .iter()
        .map(|id| {
            meta.get(id)?
                .ok_or(syncret_store::Error::Refused(format!("{id} missing")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    parents_first(versions)
}

// the vault this node belongs to, none before init or join
pub fn load(meta: &Meta) -> Result<Option<Vault>, Error> {
    let Some(id) = meta.setting(VAULT_SETTING)? else {
        return Ok(None);
    };
    let id: [u8; 32] = id
        .try_into()
        .map_err(|_| Error::Refused("bad vault setting".into()))?;
    Vault::load(Hash(id), history(meta)?).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Clock(u64);

    impl Clock {
        fn at(&mut self, key: &NodeKey) -> Timestamp {
            self.0 += 1;
            Timestamp {
                wall_ms: self.0,
                counter: 0,
                node: key.id(),
            }
        }
    }

    fn key() -> NodeKey {
        NodeKey::generate().unwrap()
    }

    // a vault started by admin with its genesis admitted
    fn started(admin: &NodeKey, clock: &mut Clock) -> (Vault, Version) {
        let first = genesis(admin, "pc", clock.at(admin));
        let mut vault = Vault::new(first.id());
        assert!(vault.admit(&first).unwrap());
        (vault, first)
    }

    fn change(
        key: &NodeKey,
        vault: &Vault,
        parents: &[&Version],
        clock: &mut Clock,
        edit: impl FnOnce(&mut Members, Timestamp),
    ) -> Version {
        let hlc = clock.at(key);
        let mut members = vault.members().clone();
        edit(&mut members, hlc);
        signed(key, parents.iter().map(|v| v.id()).collect(), &members, hlc)
    }

    #[test]
    fn genesis_names_its_author_as_the_only_admin() {
        let admin = key();
        let mut clock = Clock(0);
        let (vault, _) = started(&admin, &mut clock);
        assert!(vault.members().is_admin(&admin.id()));
        assert_eq!(vault.members().all().count(), 1);
    }

    #[test]
    fn a_genesis_with_extra_members_or_of_another_vault_is_refused() {
        let admin = key();
        let mut clock = Clock(0);
        let mut members = Members::default();
        members.add(admin.id(), "pc", true);
        members.add(key().id(), "sneaky", true);
        let crowded = signed(&admin, Vec::new(), &members, clock.at(&admin));
        assert!(Vault::new(crowded.id()).admit(&crowded).is_err());
        let (mut vault, _) = started(&admin, &mut clock);
        let other = genesis(&admin, "pc", clock.at(&admin));
        assert!(vault.admit(&other).is_err());
    }

    #[test]
    fn a_membership_change_not_by_an_admin_is_refused() {
        let admin = key();
        let laptop = key();
        let stranger = key();
        let mut clock = Clock(0);
        let (mut vault, first) = started(&admin, &mut clock);
        let add_laptop = change(&admin, &vault, &[&first], &mut clock, |m, _| {
            m.add(laptop.id(), "laptop", false)
        });
        vault.admit(&add_laptop).unwrap();
        // a member that is not an admin, and a stranger, cannot add anyone
        for key in [&laptop, &stranger] {
            let sneak = change(key, &vault, &[&add_laptop], &mut clock, |m, _| {
                m.add(stranger.id(), "evil", true)
            });
            assert!(vault.admit(&sneak).is_err());
        }
        assert!(vault.members().get(&stranger.id()).is_none());
    }

    #[test]
    fn tampered_content_or_a_bad_signature_is_refused() {
        let admin = key();
        let mut clock = Clock(0);
        let (mut vault, first) = started(&admin, &mut clock);
        let mut tampered = change(&admin, &vault, &[&first], &mut clock, |m, _| {
            m.add(key().id(), "x", false)
        });
        tampered.meta = Members::default().encode();
        assert!(vault.admit(&tampered).is_err());
        let mut forged = change(&admin, &vault, &[&first], &mut clock, |m, _| {
            m.add(key().id(), "y", false)
        });
        forged.signatures[0].bytes[0] ^= 1;
        assert!(vault.admit(&forged).is_err());
    }

    #[test]
    fn two_admins_adding_at_once_merge_the_same_on_both_sides() {
        let pc = key();
        let laptop = key();
        let phone = key();
        let tablet = key();
        let mut clock = Clock(0);
        let (mut side_a, first) = started(&pc, &mut clock);
        let add_laptop = change(&pc, &side_a, &[&first], &mut clock, |m, _| {
            m.add(laptop.id(), "laptop", true)
        });
        side_a.admit(&add_laptop).unwrap();
        let mut side_b = Vault::load(first.id(), vec![add_laptop.clone(), first.clone()]).unwrap();
        let by_pc = change(&pc, &side_a, &[&add_laptop], &mut clock, |m, _| {
            m.add(phone.id(), "phone", false)
        });
        let by_laptop = change(&laptop, &side_b, &[&add_laptop], &mut clock, |m, _| {
            m.add(tablet.id(), "tablet", false)
        });
        side_a.admit(&by_pc).unwrap();
        side_a.admit(&by_laptop).unwrap();
        side_b.admit(&by_laptop).unwrap();
        side_b.admit(&by_pc).unwrap();
        assert_eq!(side_a.members(), side_b.members());
        assert_eq!(side_a.members().active().count(), 4);
    }

    #[test]
    fn revocation_wins_over_a_concurrent_change() {
        let pc = key();
        let laptop = key();
        let phone = key();
        let mut clock = Clock(0);
        let (mut vault, first) = started(&pc, &mut clock);
        let base = change(&pc, &vault, &[&first], &mut clock, |m, _| {
            m.add(laptop.id(), "laptop", true);
            m.add(phone.id(), "phone", false);
        });
        vault.admit(&base).unwrap();
        let revoke = change(&pc, &vault, &[&base], &mut clock, |m, at| {
            m.revoke(&phone.id(), at)
        });
        let rename = change(&laptop, &vault, &[&base], &mut clock, |_, _| {});
        vault.admit(&rename).unwrap();
        vault.admit(&revoke).unwrap();
        assert!(vault.members().get(&phone.id()).unwrap().revoked.is_some());
        assert_eq!(vault.members().active().count(), 2);
    }

    #[test]
    fn a_revoked_device_is_refused_after_its_revocation_only() {
        let pc = key();
        let phone = key();
        let mut clock = Clock(0);
        let (mut vault, first) = started(&pc, &mut clock);
        let add = change(&pc, &vault, &[&first], &mut clock, |m, _| {
            m.add(phone.id(), "phone", false)
        });
        vault.admit(&add).unwrap();
        let before = Version::new(
            &phone,
            "file:x",
            vec![],
            Hash([1; 32]),
            clock.at(&phone),
            vec![],
        );
        let revoke = change(&pc, &vault, &[&add], &mut clock, |m, at| {
            m.revoke(&phone.id(), at)
        });
        vault.admit(&revoke).unwrap();
        let after = Version::new(
            &phone,
            "file:x",
            vec![],
            Hash([2; 32]),
            clock.at(&phone),
            vec![],
        );
        assert!(vault.check_author(&before).is_ok());
        assert!(vault.check_author(&after).is_err());
        let outsider = key();
        let theirs = Version::new(
            &outsider,
            "file:x",
            vec![],
            Hash([3; 32]),
            clock.at(&outsider),
            vec![],
        );
        assert!(vault.check_author(&theirs).is_err());
    }

    #[test]
    fn a_backdated_revocation_is_refused() {
        let pc = key();
        let phone = key();
        let mut clock = Clock(10);
        let (mut vault, first) = started(&pc, &mut clock);
        let add = change(&pc, &vault, &[&first], &mut clock, |m, _| {
            m.add(phone.id(), "phone", false)
        });
        vault.admit(&add).unwrap();
        let early = Timestamp {
            wall_ms: 1,
            counter: 0,
            node: pc.id(),
        };
        let backdated = change(&pc, &vault, &[&add], &mut clock, |m, _| {
            m.revoke(&phone.id(), early)
        });
        assert!(vault.admit(&backdated).is_err());
    }

    #[test]
    fn a_member_list_must_be_canonical() {
        let mut members = Members::default();
        members.add(NodeId([2; 32]), "b", false);
        members.add(NodeId([1; 32]), "a", true);
        let bytes = members.encode();
        assert_eq!(Members::decode(&bytes).unwrap(), members);
        // the same two members in the wrong order
        let mut list: Vec<&Member> = members.all().collect();
        list.reverse();
        let swapped = postcard::to_stdvec(&list).unwrap();
        assert!(Members::decode(&swapped).is_err());
    }
}
