//! Cryptographic random generation adapter.
//!
//! Pure Ed25519 operations live on the domain identity types; this adapter
//! only generates random seeds/nonces from the operating system.

use nod_domain::errors::NodError;
use nod_domain::identity::{NodeKeypair, Nonce};

/// Fills an array with OS randomness.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], NodError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| NodError::internal(format!("cannot obtain OS randomness: {error}")))?;
    Ok(bytes)
}

/// Generates a fresh Ed25519 node keypair.
pub fn generate_node_keypair() -> Result<NodeKeypair, NodError> {
    Ok(NodeKeypair::from_secret_bytes(random_bytes::<32>()?))
}

/// Generates a fresh 32-byte protocol nonce.
pub fn random_nonce() -> Result<Nonce, NodError> {
    Ok(Nonce::from_bytes(random_bytes::<32>()?))
}
