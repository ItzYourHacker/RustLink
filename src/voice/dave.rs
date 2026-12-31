use std::collections::HashMap;
use std::num::NonZeroU16;

use davey::{DAVE_PROTOCOL_VERSION, DaveSession, MediaType, ProposalsOperationType};
use serde_json::{Value, json};

pub const LATEST: u16 = DAVE_PROTOCOL_VERSION;
pub const SILENCE: &[u8] = &[0xf8, 0xff, 0xfe];

pub const PREPARE_TRANSITION: u8 = 21;
pub const EXECUTE_TRANSITION: u8 = 22;
pub const TRANSITION_READY: u8 = 23;
pub const PREPARE_EPOCH: u8 = 24;
pub const EXTERNAL_SENDER: u8 = 25;
const KEY_PACKAGE: u8 = 26;
pub const PROPOSALS: u8 = 27;
pub const COMMIT_WELCOME: u8 = 28;
pub const ANNOUNCE_COMMIT: u8 = 29;
pub const WELCOME: u8 = 30;
const INVALID_COMMIT_WELCOME: u8 = 31;

const FAILURE_TOLERANCE: u32 = 36;
const PASSTHROUGH_SECONDS: u32 = 10;

pub enum Say {
    Json(u8, Value),
    Binary(u8, Vec<u8>),
}

pub struct Dave {
    pub version: u16,
    user: u64,
    channel: u64,
    session: Option<DaveSession>,
    pub external_sender_set: bool,
    external_sender: Option<Vec<u8>>,
    transitions: HashMap<u16, u16>,
    last_transition: u16,
    downgraded: bool,
    downgrading: bool,
    failures: u32,
    encryption_failures: u32,
    outbox: Vec<Say>,
}

impl Dave {
    pub fn new(version: u16, user: u64, channel: u64) -> Result<Self, String> {
        let mut dave = Self {
            version,
            user,
            channel,
            session: None,
            external_sender_set: false,
            external_sender: None,
            transitions: HashMap::new(),
            last_transition: 0,
            downgraded: false,
            downgrading: false,
            failures: 0,
            encryption_failures: 0,
            outbox: Vec::new(),
        };
        dave.reinit()?;
        Ok(dave)
    }

    pub fn take_outbox(&mut self) -> Vec<Say> {
        std::mem::take(&mut self.outbox)
    }

    fn reinit(&mut self) -> Result<(), String> {
        self.transitions.clear();
        self.downgrading = false;
        self.external_sender_set = false;
        self.failures = 0;
        self.encryption_failures = 0;
        let Some(version) = NonZeroU16::new(self.version) else {
            if let Some(session) = &mut self.session {
                let _ = session.reset();
                session.set_passthrough_mode(true, Some(PASSTHROUGH_SECONDS));
            }
            return Ok(());
        };
        let session = match &mut self.session {
            Some(session) => {
                session.reinit(version, self.user, self.channel, None).map_err(|reason| reason.to_string())?;
                session
            }
            None => {
                let session = DaveSession::new(version, self.user, self.channel, None);
                self.session.insert(session.map_err(|reason| reason.to_string())?)
            }
        };
        if let Some(sender) = &self.external_sender {
            self.external_sender_set = session.set_external_sender(sender).is_ok();
        }
        self.offer_key_package()
    }

    pub fn turn_off(&mut self) -> Result<(), String> {
        self.version = 0;
        self.reinit()
    }

    pub fn offer_key_package(&mut self) -> Result<(), String> {
        if let Some(session) = &mut self.session {
            let package = session.create_key_package().map_err(|reason| reason.to_string())?;
            self.outbox.retain(|say| !matches!(say, Say::Binary(KEY_PACKAGE, _)));
            self.outbox.push(Say::Binary(KEY_PACKAGE, package));
        }
        Ok(())
    }

    pub fn set_external_sender(&mut self, sender: &[u8]) -> Result<(), String> {
        let session = self.session.as_mut().ok_or("No session available")?;
        if self.external_sender_set && self.external_sender.as_deref() == Some(sender) {
            return Ok(());
        }
        session.set_external_sender(sender).map_err(|reason| reason.to_string())?;
        self.external_sender = Some(sender.to_vec());
        self.external_sender_set = true;
        Ok(())
    }

    pub fn prepare_transition(&mut self, id: u16, version: u16) -> Result<bool, String> {
        self.transitions.insert(id, version);
        if let Some(session) = &mut self.session {
            session.prepare_transition(id, version).map_err(|reason| reason.to_string())?;
        }
        if id == 0 {
            self.execute_transition(0)?;
            return Ok(false);
        }
        if version == 0 {
            self.downgrading = true;
            if let Some(session) = &mut self.session {
                session.set_passthrough_mode(true, Some(PASSTHROUGH_SECONDS));
            }
        }
        Ok(true)
    }

    pub fn execute_transition(&mut self, id: u16) -> Result<(), String> {
        let Some(version) = self.transitions.remove(&id) else { return Ok(()) };
        let before = std::mem::replace(&mut self.version, version);
        self.downgrading = false;
        if let Some(session) = &mut self.session {
            session.execute_transition(id).map_err(|reason| reason.to_string())?;
        }
        if before != version && version == 0 {
            self.downgraded = true;
        } else if id > 0 && self.downgraded && version > 0 {
            self.downgraded = false;
            if let Some(session) = &mut self.session {
                session.set_passthrough_mode(true, Some(PASSTHROUGH_SECONDS));
            }
        }
        self.failures = 0;
        self.encryption_failures = 0;
        self.last_transition = id;
        Ok(())
    }

    pub fn prepare_epoch(&mut self, epoch: u64, version: u16) -> Result<(), String> {
        if epoch != 1 {
            return Ok(());
        }
        self.version = version;
        self.downgraded = false;
        self.reinit()
    }

    pub fn recover(&mut self) -> Result<(), String> {
        self.recover_from(self.last_transition)
    }

    fn recover_from(&mut self, transition: u16) -> Result<(), String> {
        self.outbox.push(Say::Json(INVALID_COMMIT_WELCOME, json!({"transition_id": transition})));
        self.reinit()
    }

    pub fn process_proposals(&mut self, payload: &[u8], connected: &[u64]) -> Result<Option<Vec<u8>>, String> {
        let session = self.session.as_mut().ok_or("No session available")?;
        let (operation, proposals) = payload.split_first().ok_or("Attempt to access memory outside buffer bounds")?;
        let operation = match operation {
            0 => ProposalsOperationType::APPEND,
            _ => ProposalsOperationType::REVOKE,
        };
        let result =
            session.process_proposals(operation, proposals, Some(connected)).map_err(|reason| reason.to_string())?;
        Ok(result.map(|result| [result.commit, result.welcome.unwrap_or_default()].concat()))
    }

    pub fn process_group_change(&mut self, payload: &[u8], welcome: bool) -> Result<Option<u16>, String> {
        let session = self.session.as_mut().ok_or("No session available")?;
        let (id, change) = payload.split_first_chunk::<2>().ok_or("Attempt to access memory outside buffer bounds")?;
        let id = u16::from_be_bytes(*id);
        let changed = if welcome {
            session.process_welcome(change, None).map(|()| true).ok()
        } else {
            session.process_commit(change, None).ok()
        };
        match changed {
            Some(true) => {}
            Some(false) => return Ok(None),
            None => {
                self.recover_from(id)?;
                return Ok(None);
            }
        }
        if id == 0 {
            session.prepare_transition(0, self.version).map_err(|reason| reason.to_string())?;
            self.last_transition = 0;
            return Ok(None);
        }
        let version = *self.transitions.entry(id).or_insert(self.version);
        session.prepare_transition(id, version).map_err(|reason| reason.to_string())?;
        Ok(Some(id))
    }

    pub fn encrypt(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let session = self.session.as_mut().filter(|session| session.can_encrypt());
        let Some(session) = session.filter(|_| frame != SILENCE && !self.downgrading && self.version != 0) else {
            return Some(frame.to_vec());
        };
        if let Ok(sealed) = session.encrypt_opus(frame) {
            self.encryption_failures = 0;
            return Some(sealed.into_owned());
        }
        if self.transitions.is_empty() {
            self.encryption_failures += 1;
            if self.encryption_failures > FAILURE_TOLERANCE {
                let _ = self.recover();
            }
        }
        None
    }

    pub fn decrypt(&mut self, frame: Vec<u8>, user: u64) -> Option<Vec<u8>> {
        if frame == SILENCE {
            return Some(frame);
        }
        let Some(session) = self.session.as_mut().filter(|session| session.is_ready()) else {
            let clear = self.version == 0 || !self.transitions.is_empty() || self.downgrading;
            return clear.then_some(frame);
        };
        if self.version == 0 && !session.can_passthrough(user) {
            return Some(frame);
        }
        if let Ok(opened) = session.decrypt(user, MediaType::AUDIO, &frame) {
            self.failures = 0;
            return Some(opened);
        }
        if self.transitions.is_empty() {
            self.failures += 1;
            if self.failures > FAILURE_TOLERANCE {
                let _ = self.recover();
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_stay_clear_until_the_group_is_ready() -> Result<(), String> {
        let mut dave = Dave::new(1, 100, 200)?;
        assert!(matches!(dave.take_outbox().as_slice(), [Say::Binary(KEY_PACKAGE, _)]));
        assert_eq!(dave.encrypt(b"frame").as_deref(), Some(&b"frame"[..]));
        assert_eq!(dave.decrypt(b"frame".to_vec(), 5), None);
        assert!(dave.prepare_transition(3, 0)?);
        dave.execute_transition(3)?;
        assert_eq!(dave.version, 0);
        assert_eq!(dave.decrypt(b"frame".to_vec(), 5).as_deref(), Some(&b"frame"[..]));
        Ok(())
    }

    #[test]
    fn a_broken_commit_asks_for_a_new_group() -> Result<(), String> {
        let mut dave = Dave::new(1, 100, 200)?;
        dave.take_outbox();
        assert_eq!(dave.process_group_change(&[0, 7, 1, 2, 3], true)?, None);
        let said = dave.take_outbox();
        assert!(matches!(&said[0], Say::Json(INVALID_COMMIT_WELCOME, value) if value["transition_id"] == 7));
        assert!(matches!(said[1], Say::Binary(KEY_PACKAGE, _)));
        Ok(())
    }
}
