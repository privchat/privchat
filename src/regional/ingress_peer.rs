//! Proof of Msg ingress authority, separate from the forwarded Gate identity.
use anyhow::{ensure, Result};
use hmac::{Hmac, Mac};
use privchat_internal::{Registration, RoutedHop, ROUTE_FORMAT};
use sha2::Sha256;
use std::collections::HashMap;

pub type PeerKeys = HashMap<u64, PeerKey>;

/// A challenged connection cannot fall back to direct Gate registration.
pub(crate) fn verify_role(
    peers: &PeerKeys,
    challenge: Option<[u8; 32]>,
    registration: &Registration,
    term: u64,
    via: Option<&RoutedHop>,
) -> Result<()> {
    match (via, challenge) {
        (None, None) => Ok(()),
        (Some(hop), Some(nonce)) => peers
            .get(&hop.node)
            .ok_or_else(|| anyhow::anyhow!("unauthorized Msg ingress"))?
            .verify(&nonce, registration, term, hop),
        _ => anyhow::bail!("Msg challenge and registration role mismatch"),
    }
}

/// Only the scoped key reaches the ingress. No voter secret is serialized.
#[derive(Clone)]
pub struct PeerKey {
    node: u64,
    key: [u8; 32],
}

impl PeerKey {
    pub fn derive(cluster: &str, node: u64, secret: &[u8]) -> Result<Self> {
        ensure!(node > 0 && secret.len() >= 32, "invalid Msg ingress key");
        let mut mac = Hmac::<Sha256>::new_from_slice(secret)?;
        mac.update(b"privchat/msg-ingress/v1\0");
        mac.update(&node.to_be_bytes());
        mac.update(cluster.as_bytes());
        Ok(Self {
            node,
            key: mac.finalize().into_bytes().into(),
        })
    }

    fn registration_mac(
        &self,
        nonce: &[u8; 32],
        reg: &Registration,
        term: u64,
    ) -> Result<Hmac<Sha256>> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key)?;
        mac.update(nonce);
        mac.update(&serde_json::to_vec(&(ROUTE_FORMAT, self.node, term, reg))?);
        Ok(mac)
    }

    pub fn sign(&self, nonce: &[u8; 32], reg: &Registration, term: u64) -> Result<RoutedHop> {
        let proof = self
            .registration_mac(nonce, reg, term)?
            .finalize()
            .into_bytes()
            .into();
        Ok(RoutedHop {
            node: self.node,
            term,
            format: ROUTE_FORMAT.into(),
            proof,
        })
    }

    pub fn verify(
        &self,
        nonce: &[u8; 32],
        reg: &Registration,
        term: u64,
        hop: &RoutedHop,
    ) -> Result<()> {
        hop.validate(term)?;
        ensure!(hop.node == self.node, "wrong Msg ingress");
        self.registration_mac(nonce, reg, term)?
            .verify_slice(&hop.proof)
            .map_err(|_| anyhow::anyhow!("invalid Msg ingress proof"))
    }
}

#[test]
fn proof_is_bound_to_connection_cluster_term_and_registration() -> Result<()> {
    let key = PeerKey::derive("a", 1, &[42; 32])?;
    let mut reg: Registration = serde_json::from_str(r#"{"gate":"g","secret":"s"}"#)?;
    let mut via = key.sign(&[1; 32], &reg, 3)?;
    key.verify(&[1; 32], &reg, 3, &via)?;
    assert!(key.verify(&[2; 32], &reg, 3, &via).is_err());
    assert!(key.verify(&[1; 32], &reg, 4, &via).is_err());
    assert!(PeerKey::derive("b", 1, &[42; 32])?
        .verify(&[1; 32], &reg, 3, &via)
        .is_err());
    reg.slot = 1;
    assert!(key.verify(&[1; 32], &reg, 3, &via).is_err());
    reg.slot = 0;
    via.node = 2;
    assert!(PeerKey::derive("a", 2, &[42; 32])?
        .verify(&[1; 32], &reg, 3, &via)
        .is_err());
    Ok(())
}

#[test]
fn challenged_role_cannot_fall_back_or_skip_registration() -> Result<()> {
    let key = PeerKey::derive("region", 2, &[7; 32])?;
    let reg: Registration = serde_json::from_str(r#"{"gate":"g","secret":"s"}"#)?;
    let nonce = [4; 32];
    let hop = key.sign(&nonce, &reg, 8)?;
    let mut peers = PeerKeys::new();
    verify_role(&peers, None, &reg, 8, None)?;
    assert!(verify_role(&peers, Some(nonce), &reg, 8, Some(&hop)).is_err());
    peers.insert(2, key);
    assert!(verify_role(&peers, None, &reg, 8, Some(&hop)).is_err());
    assert!(verify_role(&peers, Some(nonce), &reg, 8, None).is_err());
    verify_role(&peers, Some(nonce), &reg, 8, Some(&hop))?;
    Ok(())
}
