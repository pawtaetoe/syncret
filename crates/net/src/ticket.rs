use data_encoding::BASE32_NOPAD;
use serde::{Deserialize, Serialize};
use syncret_core::{Hash, NodeId};

use crate::Error;

const PREFIX: &str = "syncret-";

// what a new device needs to join, shown once by an admin
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub vault: Hash,
    pub admin: NodeId,
    pub addrs: Vec<String>,
    pub secret: [u8; 32],
    pub expires_ms: u64,
}

impl Ticket {
    // the ticket as text, with a checksum so a typo is caught before dialling
    pub fn encode(&self) -> String {
        let mut bytes = postcard::to_stdvec(self).expect("ticket encodes");
        let check = blake3::hash(&bytes);
        bytes.extend_from_slice(&check.as_bytes()[..4]);
        format!("{PREFIX}{}", BASE32_NOPAD.encode(&bytes).to_lowercase())
    }

    pub fn decode(text: &str) -> Result<Self, Error> {
        let damaged = || Error::Refused("the ticket is damaged, copy it again".into());
        let body = text.trim().strip_prefix(PREFIX).ok_or_else(damaged)?;
        let bytes = BASE32_NOPAD
            .decode(body.to_uppercase().as_bytes())
            .map_err(|_| damaged())?;
        let (data, check) = bytes
            .split_at_checked(bytes.len().wrapping_sub(4))
            .ok_or_else(damaged)?;
        if blake3::hash(data).as_bytes()[..4] != *check {
            return Err(damaged());
        }
        postcard::from_bytes(data).map_err(|_| damaged())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket() -> Ticket {
        Ticket {
            vault: Hash([1; 32]),
            admin: NodeId([2; 32]),
            addrs: vec!["192.168.1.5:4433".into()],
            secret: [3; 32],
            expires_ms: 123,
        }
    }

    #[test]
    fn round_trips_as_text() {
        let text = ticket().encode();
        assert!(text.starts_with(PREFIX));
        assert_eq!(Ticket::decode(&text).unwrap(), ticket());
        assert_eq!(
            Ticket::decode(&format!(
                "  {}\n",
                text.to_uppercase().replace("SYNCRET-", PREFIX)
            ))
            .unwrap(),
            ticket()
        );
    }

    #[test]
    fn any_changed_character_is_caught() {
        let text = ticket().encode();
        for i in PREFIX.len()..text.len() {
            let mut altered: Vec<char> = text.chars().collect();
            altered[i] = if altered[i] == 'a' { 'b' } else { 'a' };
            let altered: String = altered.into_iter().collect();
            assert!(
                Ticket::decode(&altered).is_err(),
                "change at {i} not caught"
            );
        }
        assert!(Ticket::decode("syncret-").is_err());
        assert!(Ticket::decode("hello").is_err());
    }
}
