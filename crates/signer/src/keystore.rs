//! Encrypted keystore.
//!
//! One file, many keys, each encrypted individually:
//!
//! ```text
//! magic "TOOLKS01"
//! argon2id m_cost u32 | t_cost u32 | p_cost u32 | salt [16]
//! entry count u16
//! per entry: label len u16 | label utf-8 | role u8 | pubkey [32]
//!            | nonce [24] | ciphertext [32 + 16 tag]
//! ```
//!
//! The encryption key is Argon2id(passphrase, salt); each seed is sealed with
//! XChaCha20-Poly1305 under its own random nonce, with the magic, label, role
//! and public key as associated data, so an entry cannot be relabelled,
//! re-roled or swapped onto another address without failing decryption.
//! Decryption also re-derives the public key from the seed and refuses a
//! mismatch.
//!
//! The file must not be readable by group or others (checked on open; created
//! with mode 0600). There is no serialization framework here by design.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use thiserror::Error;
use tool_types::Pubkey;
use zeroize::Zeroizing;

use crate::key::SigningKey;

const MAGIC: &[u8; 8] = b"TOOLKS01";
const TAG_LEN: usize = 16;

/// Keystore failures. None carries key material.
#[derive(Debug, Error)]
pub enum KeystoreError {
    /// Filesystem failure.
    #[error("keystore io: {0}")]
    Io(#[from] std::io::Error),
    /// The file is readable or writable by group/others.
    #[error("keystore {path} has mode {mode:o}; it must not be accessible to group or others")]
    InsecurePermissions {
        /// The file.
        path: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
    /// Permissions cannot be verified on this platform, so the file is refused.
    #[error("keystore permissions cannot be verified on this platform")]
    UnverifiablePermissions,
    /// Not a keystore, or a corrupt one.
    #[error("keystore format: {0}")]
    Format(&'static str),
    /// Wrong passphrase, or an entry was tampered with.
    #[error("keystore entry {label:?} failed to decrypt (wrong passphrase or tampered)")]
    Decrypt {
        /// The entry label.
        label: String,
    },
    /// The decrypted seed does not produce the recorded public key.
    #[error("keystore entry {0:?} does not match its recorded public key")]
    PubkeyMismatch(String),
    /// A label is already used.
    #[error("keystore already has an entry labelled {0:?}")]
    DuplicateLabel(String),
    /// Key derivation failed.
    #[error("key derivation: {0}")]
    Kdf(String),
    /// Randomness unavailable.
    #[error("operating-system randomness unavailable")]
    Randomness,
}

/// What a key is for (06-keys-and-signing.md §2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRole {
    /// Executes strategy trades.
    Trading,
    /// Pays fees only.
    FeePayer,
}

impl KeyRole {
    const fn byte(self) -> u8 {
        match self {
            Self::Trading => 1,
            Self::FeePayer => 2,
        }
    }
    const fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Trading),
            2 => Some(Self::FeePayer),
            _ => None,
        }
    }
}

/// Public information about an entry. Safe to log and display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInfo {
    /// Operator label.
    pub label: String,
    /// Role.
    pub role: KeyRole,
    /// Public key.
    pub pubkey: Pubkey,
}

struct Entry {
    info: KeyInfo,
    nonce: [u8; 24],
    ciphertext: Vec<u8>,
}

/// KDF cost parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KdfParams {
    /// Memory in KiB.
    pub m_cost: u32,
    /// Iterations.
    pub t_cost: u32,
    /// Parallelism.
    pub p_cost: u32,
}

impl KdfParams {
    /// OWASP-recommended Argon2id parameters (19 MiB, 2 iterations).
    pub const RECOMMENDED: Self = Self {
        m_cost: 19_456,
        t_cost: 2,
        p_cost: 1,
    };
}

/// An opened keystore file (entries still encrypted).
pub struct Keystore {
    path: PathBuf,
    params: KdfParams,
    salt: [u8; 16],
    entries: Vec<Entry>,
}

fn random<const N: usize>() -> Result<[u8; N], KeystoreError> {
    let mut out = [0u8; N];
    getrandom::getrandom(&mut out).map_err(|_| KeystoreError::Randomness)?;
    Ok(out)
}

fn cipher(
    passphrase: &str,
    params: KdfParams,
    salt: &[u8; 16],
) -> Result<XChaCha20Poly1305, KeystoreError> {
    let argon = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        argon2::Params::new(params.m_cost, params.t_cost, params.p_cost, Some(32))
            .map_err(|e| KeystoreError::Kdf(e.to_string()))?,
    );
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|e| KeystoreError::Kdf(e.to_string()))?;
    Ok(XChaCha20Poly1305::new(key.as_ref().into()))
}

fn aad(info: &KeyInfo) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(info.label.as_bytes());
    out.push(info.role.byte());
    out.extend_from_slice(info.pubkey.as_bytes());
    out
}

#[cfg(unix)]
fn check_permissions(path: &Path) -> Result<(), KeystoreError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(KeystoreError::InsecurePermissions {
            path: path.to_owned(),
            mode,
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_permissions(_path: &Path) -> Result<(), KeystoreError> {
    Err(KeystoreError::UnverifiablePermissions)
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], KeystoreError> {
        if self.0.len() < n {
            return Err(KeystoreError::Format("truncated"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], KeystoreError> {
        self.take(N)?
            .try_into()
            .map_err(|_| KeystoreError::Format("truncated"))
    }
    fn u32(&mut self) -> Result<u32, KeystoreError> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u16(&mut self) -> Result<u16, KeystoreError> {
        Ok(u16::from_le_bytes(self.array()?))
    }
}

impl Keystore {
    /// Create an empty keystore file with mode 0600. Refuses to overwrite.
    ///
    /// # Errors
    /// [`KeystoreError`].
    pub fn create(path: impl AsRef<Path>, params: KdfParams) -> Result<Self, KeystoreError> {
        let store = Self {
            path: path.as_ref().to_owned(),
            params,
            salt: random()?,
            entries: Vec::new(),
        };
        store.write(true)?;
        Ok(store)
    }

    /// Open a keystore, checking its permissions first.
    ///
    /// # Errors
    /// [`KeystoreError`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, KeystoreError> {
        let path = path.as_ref();
        check_permissions(path)?;
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        let mut c = Cursor(&bytes);
        if c.take(8)? != MAGIC {
            return Err(KeystoreError::Format("not a keystore"));
        }
        let params = KdfParams {
            m_cost: c.u32()?,
            t_cost: c.u32()?,
            p_cost: c.u32()?,
        };
        let salt = c.array()?;
        let count = c.u16()?;
        let mut entries = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            let label_len = usize::from(c.u16()?);
            let label = std::str::from_utf8(c.take(label_len)?)
                .map_err(|_| KeystoreError::Format("label is not utf-8"))?
                .to_owned();
            let role = KeyRole::from_byte(c.array::<1>()?[0])
                .ok_or(KeystoreError::Format("unknown role"))?;
            let pubkey = Pubkey::new(c.array()?);
            let nonce = c.array()?;
            let ciphertext = c.take(32 + TAG_LEN)?.to_vec();
            entries.push(Entry {
                info: KeyInfo {
                    label,
                    role,
                    pubkey,
                },
                nonce,
                ciphertext,
            });
        }
        if !c.0.is_empty() {
            return Err(KeystoreError::Format("trailing bytes"));
        }
        Ok(Self {
            path: path.to_owned(),
            params,
            salt,
            entries,
        })
    }

    /// Public information about every entry.
    #[must_use]
    pub fn list(&self) -> Vec<KeyInfo> {
        self.entries.iter().map(|e| e.info.clone()).collect()
    }

    /// Add a key: freshly generated from OS randomness, or `seed` when
    /// importing. Returns its public key.
    ///
    /// # Errors
    /// [`KeystoreError`].
    pub fn add(
        &mut self,
        passphrase: &str,
        label: &str,
        role: KeyRole,
        seed: Option<Zeroizing<[u8; 32]>>,
    ) -> Result<Pubkey, KeystoreError> {
        if self.entries.iter().any(|e| e.info.label == label) {
            return Err(KeystoreError::DuplicateLabel(label.to_owned()));
        }
        // Prove the passphrase matches existing entries before adding one
        // that would be unreadable with the others.
        if let Some(first) = self.entries.first() {
            self.decrypt(passphrase, first)?;
        }
        let seed = match seed {
            Some(seed) => seed,
            None => Zeroizing::new(random()?),
        };
        let key = SigningKey::from_seed(&seed);
        let info = KeyInfo {
            label: label.to_owned(),
            role,
            pubkey: key.pubkey(),
        };
        let nonce: [u8; 24] = random()?;
        let mut sealed = Zeroizing::new(*key.seed());
        let tag = cipher(passphrase, self.params, &self.salt)?
            .encrypt_in_place_detached(&nonce.into(), &aad(&info), sealed.as_mut())
            .map_err(|_| KeystoreError::Format("encryption failed"))?;
        let mut ciphertext = sealed.to_vec();
        ciphertext.extend_from_slice(&tag);
        self.entries.push(Entry {
            info,
            nonce,
            ciphertext,
        });
        self.write(false)?;
        Ok(key.pubkey())
    }

    fn decrypt(&self, passphrase: &str, entry: &Entry) -> Result<SigningKey, KeystoreError> {
        let (body, tag) = entry.ciphertext.split_at(32);
        let mut seed: Zeroizing<[u8; 32]> = Zeroizing::new(
            body.try_into()
                .map_err(|_| KeystoreError::Format("seed length"))?,
        );
        cipher(passphrase, self.params, &self.salt)?
            .decrypt_in_place_detached(
                &entry.nonce.into(),
                &aad(&entry.info),
                seed.as_mut(),
                tag.into(),
            )
            .map_err(|_| KeystoreError::Decrypt {
                label: entry.info.label.clone(),
            })?;
        let key = SigningKey::from_seed(&seed);
        if key.pubkey() != entry.info.pubkey {
            return Err(KeystoreError::PubkeyMismatch(entry.info.label.clone()));
        }
        Ok(key)
    }

    /// Decrypt the entries with the given labels into signing keys.
    ///
    /// # Errors
    /// [`KeystoreError`] for a wrong passphrase, tampering or a missing label.
    pub fn unlock(
        &self,
        passphrase: &str,
        labels: &[&str],
    ) -> Result<Vec<SigningKey>, KeystoreError> {
        labels
            .iter()
            .map(|label| {
                let entry = self
                    .entries
                    .iter()
                    .find(|e| e.info.label == *label)
                    .ok_or(KeystoreError::Format("no entry with that label"))?;
                self.decrypt(passphrase, entry)
            })
            .collect()
    }

    fn write(&self, create_new: bool) -> Result<(), KeystoreError> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&self.params.m_cost.to_le_bytes());
        out.extend_from_slice(&self.params.t_cost.to_le_bytes());
        out.extend_from_slice(&self.params.p_cost.to_le_bytes());
        out.extend_from_slice(&self.salt);
        let count = u16::try_from(self.entries.len())
            .map_err(|_| KeystoreError::Format("too many entries"))?;
        out.extend_from_slice(&count.to_le_bytes());
        for e in &self.entries {
            let label_len = u16::try_from(e.info.label.len())
                .map_err(|_| KeystoreError::Format("label too long"))?;
            out.extend_from_slice(&label_len.to_le_bytes());
            out.extend_from_slice(e.info.label.as_bytes());
            out.push(e.info.role.byte());
            out.extend_from_slice(e.info.pubkey.as_bytes());
            out.extend_from_slice(&e.nonce);
            out.extend_from_slice(&e.ciphertext);
        }
        // Write a sibling temp file with 0600 and rename, so a crash never
        // leaves a half-written keystore.
        let tmp = self.path.with_extension("tmp");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if create_new && self.path.exists() {
            return Err(KeystoreError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "keystore already exists",
            )));
        }
        let _ = fs::remove_file(&tmp);
        let mut file = options.open(&tmp)?;
        file.write_all(&out)?;
        file.sync_all()?;
        fs::rename(&tmp, &self.path)?;
        check_permissions(&self.path)
    }
}
