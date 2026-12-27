//! Values that only the gateway can read (decision 17). Each is sealed with AES-256-GCM in the bound form of
//! `ever-crypto-envelope`: it names the key that sealed it, and it opens only at the place it was made for, so
//! a value that was moved to another row or another gateway is worth nothing.
//!
//! The keys are lines of a file, the newest first: a name and 32 bytes as base64url. For a new key a line is
//! added in front; [`crate::store::Store::seal_again`] then seals every value with it, and the old line can go.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_crypto_envelope::{Format, open_envelope, seal_envelope};
use ever_one_app_gateway_core::{Key, Millis};
use ever_one_crypto::es256::Es256Signer;
use ring::rand::{SecureRandom as _, SystemRandom};
use zeroize::Zeroizing;

use crate::link::ControlKey;

/// What every sealed value of a gateway begins with.
const PREFIX: &str = "gtw1";

/// Why a value is not sealed or opened. It says nothing about the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VaultError {
    /// The file of keys is empty, or a line is not a name and 32 bytes.
    #[error("line {0} of the file with the sealing keys cannot be read")]
    Keys(usize),
    /// No key has the name that the value gives.
    #[error("the key that sealed a value is not in the file with the sealing keys")]
    Missing,
    /// It was changed, or made for another place.
    #[error("a sealed value cannot be opened")]
    Sealed,
    /// The random source of this computer does not answer.
    #[error("this computer gives no random numbers")]
    Random,
}

struct SealingKey {
    name: String,
    bytes: Zeroizing<Vec<u8>>,
}

/// The sealing keys of one gateway.
pub struct Vault {
    gateway: String,
    /// The newest first. There is at least one.
    keys: Vec<SealingKey>,
    random: SystemRandom,
}

impl fmt::Debug for Vault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = self.keys.iter().map(|key| &key.name);
        out.debug_list().entries(names).finish()
    }
}

fn random_bytes<const N: usize>(random: &SystemRandom) -> Result<[u8; N], VaultError> {
    let mut bytes = [0; N];
    random.fill(&mut bytes).map_err(|_| VaultError::Random)?;
    Ok(bytes)
}

impl Vault {
    /// Reads the lines of the file for the gateway with this id. Empty lines and lines with `#` say nothing.
    ///
    /// # Errors
    /// [`VaultError::Keys`] with the number of the line that is wrong, or 0 when there is none.
    pub fn read(gateway: &str, file: &str) -> Result<Self, VaultError> {
        let mut keys: Vec<SealingKey> = Vec::new();
        for (number, line) in (1..).zip(file.lines()) {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let wrong = VaultError::Keys(number);
            let (name, bytes) = line.split_once(' ').ok_or(wrong)?;
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
            let known = keys.iter().any(|key| key.name == name);
            if name.is_empty() || !name.chars().all(plain) || known {
                return Err(wrong);
            }
            let bytes = URL_SAFE_NO_PAD.decode(bytes.trim()).map_err(|_| wrong)?;
            let bytes = Zeroizing::new(bytes);
            if bytes.len() != 32 {
                return Err(wrong);
            }
            let name = name.to_owned();
            keys.push(SealingKey { name, bytes });
        }
        if keys.is_empty() {
            return Err(VaultError::Keys(0));
        }
        let gateway = gateway.to_owned();
        let random = SystemRandom::new();
        Ok(Self {
            gateway,
            keys,
            random,
        })
    }

    /// A line for the file with a new key. It is as secret as the file.
    ///
    /// # Errors
    /// When this computer gives no random numbers.
    pub fn new_line(name: &str) -> Result<Zeroizing<String>, VaultError> {
        let bytes = Zeroizing::new(random_bytes::<32>(&SystemRandom::new())?);
        let bytes = Zeroizing::new(URL_SAFE_NO_PAD.encode(*bytes));
        Ok(Zeroizing::new(format!("{name} {}", *bytes)))
    }

    /// Seals a value for one place, such as `keys/<id>`.
    ///
    /// # Errors
    /// When this computer gives no random numbers.
    pub fn seal(&self, place: &str, value: &[u8]) -> Result<String, VaultError> {
        let key = self.keys.first().ok_or(VaultError::Missing)?;
        let bound = self.bound(place);
        let nonce = random_bytes::<12>(&self.random)?;
        seal_envelope(value, &key.bytes, &nonce, form(&key.name, &bound))
            .map_err(|_| VaultError::Sealed)
    }

    /// Opens what was sealed for this place.
    ///
    /// # Errors
    /// When the key is gone, the value was changed, or it belongs to another place.
    pub fn open(&self, place: &str, sealed: &str) -> Result<Zeroizing<Vec<u8>>, VaultError> {
        let name = sealed_by(sealed).ok_or(VaultError::Sealed)?;
        let key = self.keys.iter().find(|key| key.name == name);
        let key = key.ok_or(VaultError::Missing)?;
        let bound = self.bound(place);
        open_envelope(sealed, &key.bytes, form(&key.name, &bound))
            .map(Zeroizing::new)
            .map_err(|_| VaultError::Sealed)
    }

    /// The value sealed with the newest key; nothing when it is already.
    ///
    /// # Errors
    /// As [`Vault::open`].
    pub fn seal_again(&self, place: &str, sealed: &str) -> Result<Option<String>, VaultError> {
        let newest = self.keys.first().ok_or(VaultError::Missing)?;
        if sealed_by(sealed) == Some(&newest.name) {
            return Ok(None);
        }
        let value = self.open(place, sealed)?;
        self.seal(place, &value).map(Some)
    }

    /// The lengths go in too, so no two places give one text.
    fn bound(&self, place: &str) -> String {
        format!("{}:{}/{place}", self.gateway.len(), self.gateway)
    }

    /// A new signing key: its public point as in a JWK, and its private part sealed for its id.
    ///
    /// # Errors
    /// When this computer gives no random numbers.
    pub fn make_key(&self) -> Result<(String, String, Vec<u8>), VaultError> {
        let (document, signer) = Es256Signer::generate().map_err(|_| VaultError::Random)?;
        let document = Zeroizing::new(document);
        let id = signer.public().thumbprint();
        let jwk = signer.public().jwk(&id);
        let half = |name: &str| jwk.get(name).and_then(|half| half.as_str());
        let (x, y) = half("x").zip(half("y")).ok_or(VaultError::Sealed)?;
        let sealed = self.seal(&place_of_key(&id), &document)?;
        Ok((x.to_owned(), y.to_owned(), sealed.into_bytes()))
    }

    /// The signer of one key of the gateway.
    ///
    /// # Errors
    /// As [`Vault::open`].
    pub fn signer(&self, key: &Key) -> Result<Es256Signer, VaultError> {
        let sealed = str::from_utf8(&key.sealed).map_err(|_| VaultError::Sealed)?;
        let document = self.open(&place_of_key(&key.id), sealed)?;
        Es256Signer::from_pkcs8(&document).map_err(|_| VaultError::Sealed)
    }

    /// A new control key (spec 088 decision 27, plan section 3, L3): its id, its public point, and its private
    /// part sealed at a place of its own, so that it can never be taken for a key that signs tokens.
    ///
    /// # Errors
    /// When this computer gives no random numbers.
    pub fn make_control_key(&self, now: Millis) -> Result<ControlKey, VaultError> {
        let (document, signer) = Es256Signer::generate().map_err(|_| VaultError::Random)?;
        let document = Zeroizing::new(document);
        let id = signer.public().thumbprint();
        let jwk = signer.public().jwk(&id);
        let half = |name: &str| jwk.get(name).and_then(|half| half.as_str());
        let (x, y) = half("x").zip(half("y")).ok_or(VaultError::Sealed)?;
        let sealed = self.seal(&place_of_control(&id), &document)?;
        let (x, y) = (x.to_owned(), y.to_owned());
        Ok(ControlKey::new(id, x, y, sealed.into_bytes(), now))
    }

    /// What signs with the control key.
    ///
    /// # Errors
    /// As [`Vault::open`].
    pub fn control_signer(&self, key: &ControlKey) -> Result<Es256Signer, VaultError> {
        let sealed = str::from_utf8(key.sealed()).map_err(|_| VaultError::Sealed)?;
        let document = self.open(&place_of_control(&key.id), sealed)?;
        Es256Signer::from_pkcs8(&document).map_err(|_| VaultError::Sealed)
    }
}

/// Where the private part of a signing key lies.
pub(crate) fn place_of_key(id: &str) -> String {
    format!("keys/{id}")
}

/// Where the private part of the control key lies.
pub(crate) fn place_of_control(id: &str) -> String {
    format!("control/{id}")
}

fn form<'a>(name: &'a str, bound: &'a str) -> Format<'a> {
    Format::Bound {
        prefix: PREFIX,
        source: name,
        aad: bound.as_bytes(),
    }
}

/// The name of the key that sealed this.
fn sealed_by(sealed: &str) -> Option<&str> {
    let (name, _) = sealed
        .strip_prefix(PREFIX)?
        .strip_prefix(':')?
        .split_once(':')?;
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(name: &str, byte: u8) -> String {
        format!("{name} {}\n", URL_SAFE_NO_PAD.encode([byte; 32]))
    }

    fn vault(gateway: &str, file: &str) -> Vault {
        Vault::read(gateway, file).unwrap()
    }

    #[test]
    fn a_value_opens_at_its_place_alone() {
        let one = vault("gtw_1", &line("k1", 1));
        let sealed = one.seal("keys/a", b"made-up").unwrap();
        assert_eq!(*one.open("keys/a", &sealed).unwrap(), b"made-up");
        assert_ne!(sealed, one.seal("keys/a", b"made-up").unwrap());
        for (gateway, place) in [("gtw_1", "keys/b"), ("gtw_2", "keys/a"), ("gtw_1", "keys")] {
            let other = vault(gateway, &line("k1", 1));
            assert_eq!(other.open(place, &sealed), Err(VaultError::Sealed));
        }
        let mut changed = sealed.clone().into_bytes();
        let last = changed.len() - 1;
        changed[last] = if changed[last] == b'A' { b'B' } else { b'A' };
        let changed = String::from_utf8(changed).unwrap();
        assert_eq!(one.open("keys/a", &changed), Err(VaultError::Sealed));
        assert_eq!(one.open("keys/a", "made-up"), Err(VaultError::Sealed));
    }

    #[test]
    fn a_new_key_takes_over_and_the_old_one_can_go() {
        let old = vault("gtw_1", &line("k1", 1));
        let sealed = old.seal("keys/a", b"made-up").unwrap();
        let both = vault("gtw_1", &(line("k2", 2) + &line("k1", 1)));
        assert_eq!(*both.open("keys/a", &sealed).unwrap(), b"made-up");
        let again = both.seal_again("keys/a", &sealed).unwrap().unwrap();
        assert_eq!(both.seal_again("keys/a", &again).unwrap(), None);
        let new = vault("gtw_1", &line("k2", 2));
        assert_eq!(*new.open("keys/a", &again).unwrap(), b"made-up");
        assert_eq!(new.open("keys/a", &sealed), Err(VaultError::Missing));
    }

    #[test]
    fn a_file_with_a_wrong_line_is_refused() {
        let made = Vault::new_line("k3").unwrap();
        let good = format!("# the newest first\n\n{}\n{}", *made, line("k1", 1));
        assert_eq!(format!("{:?}", vault("gtw_1", &good)), r#"["k3", "k1"]"#);
        let wrong = [
            (String::new(), 0),
            ("# nothing\n".into(), 0),
            ("k1".into(), 1),
            ("k1 c2hvcnQ".into(), 1),
            (line("k 1", 1), 1),
            (line("k:1", 1), 1),
            (line("k1", 1) + &line("k1", 2), 2),
        ];
        for (file, number) in wrong {
            let read = Vault::read("gtw_1", &file).map(|_| ());
            assert_eq!(read, Err(VaultError::Keys(number)), "{file}");
        }
    }

    #[test]
    fn a_signing_key_is_bound_to_its_id() {
        let vault = vault("gtw_1", &line("k1", 1));
        let (x, y, sealed) = vault.make_key().unwrap();
        let public = serde_json::json!({ "kty": "EC", "crv": "P-256", "x": x, "y": y });
        let public = ever_one_crypto::es256::Es256PublicKey::from_jwk(&public).unwrap();
        let mut key = Key {
            id: public.thumbprint(),
            x,
            y,
            sealed,
            state: ever_one_app_gateway_core::KeyState::Signing,
            since: 0,
        };
        let signature = vault.signer(&key).unwrap().sign(b"text").unwrap();
        assert!(public.verifies(b"text", &signature));
        key.id = "another".into();
        assert!(vault.signer(&key).is_err());
    }
}
