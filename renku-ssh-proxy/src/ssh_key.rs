//! Module to deal with ssh keys
use color_eyre::eyre::{Result, WrapErr};
use ssh_key::{PublicKey, authorized_keys};
use std::path::Path;
use std::sync::Arc;

pub fn load_private_key_from_file<P>(file: P) -> Result<russh::keys::PrivateKey>
where
    P: AsRef<Path>,
{
    russh::keys::load_secret_key(&file, None)
        .with_context(|| format!("reading private key {}", file.as_ref().display()))
}

pub fn load_public_key_from_file<P>(file: P) -> Result<russh::keys::PublicKey>
where
    P: AsRef<Path>,
{
    russh::keys::load_public_key(&file)
        .with_context(|| format!("reading public key {}", file.as_ref().display()))
}

pub fn read_public_key_from_openssh(raw: &str) -> Result<russh::keys::PublicKey> {
    russh::keys::PublicKey::from_openssh(raw).with_context(|| format!("reading public key {}", raw))
}

/// The private key the proxy uses to authenticate to session hosts.
/// Its `Debug` redacts the key material.
#[derive(Clone)]
pub struct SessionAuthKey(pub Arc<russh::keys::PrivateKey>);

impl SessionAuthKey {
    pub fn load_from_file<P>(file: P) -> Result<SessionAuthKey>
    where
        P: AsRef<Path>,
    {
        Ok(SessionAuthKey(Arc::new(load_private_key_from_file(file)?)))
    }
}

impl std::fmt::Debug for SessionAuthKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionAuthKey(***)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedKeys {
    entries: Vec<authorized_keys::Entry>,
}

impl AuthorizedKeys {
    pub fn empty() -> AuthorizedKeys {
        AuthorizedKeys { entries: vec![] }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn load_file(file: impl AsRef<Path>) -> Result<AuthorizedKeys> {
        let entries = authorized_keys::AuthorizedKeys::read_file(file)?;
        Ok(AuthorizedKeys { entries })
    }

    pub fn is_authorized(&self, pk: &PublicKey) -> bool {
        self.entries
            .iter()
            .any(|e| e.public_key().key_data() == pk.key_data())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_public_key_from_file() {
        let path =
            std::env::temp_dir().join(format!("session-host-pub-{}.pub", std::process::id()));
        std::fs::write(
            &path,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHSWqeaS0b8NVxqu8dzb3fXmQzH/Kd5ClsYNMrXA9E+I t1\n",
        )
        .unwrap();
        let key = load_public_key_from_file(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(key.algorithm(), russh::keys::Algorithm::Ed25519);
    }

    #[test]
    fn test_load_authorized_keys() {
        let path = std::env::temp_dir().join(format!("authorized-keys-{}", std::process::id()));
        std::fs::write(
            &path,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHSWqeaS0b8NVxqu8dzb3fXmQzH/Kd5ClsYNMrXA9E+I t1\n",
        )
        .unwrap();
        let akeys = AuthorizedKeys::load_file(path).unwrap();
        let pubkey_ok = PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHSWqeaS0b8NVxqu8dzb3fXmQzH/Kd5ClsYNMrXA9E+I t2",
        )
        .unwrap();
        let pubkey_fail = PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOeqvpj1YW1OacX9tn+CO1ckZy2r3osZ6JrHibitJPx5",
        )
        .unwrap();
        assert!(akeys.is_authorized(&pubkey_ok));
        assert!(!akeys.is_authorized(&pubkey_fail));
    }

    #[test]
    fn test_empty_authorized_keys() {
        let aks = AuthorizedKeys::empty();
        let pubkey_fail = PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOeqvpj1YW1OacX9tn+CO1ckZy2r3osZ6JrHibitJPx5",
        )
        .unwrap();
        assert!(!aks.is_authorized(&pubkey_fail));
    }
}
