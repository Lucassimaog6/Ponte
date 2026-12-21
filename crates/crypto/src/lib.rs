//! Identidade de dispositivos e tickets assinados.
//!
//! Fase 0: chaves Ed25519 + assinatura/verificação de tickets.
//! Fase 2: handshake Noise IK (`snow`) e cifragem ChaCha20-Poly1305 dos pacotes.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use ponte_protocol::{
    DevicePubKey,
    ticket::{SessionTicket, SignedTicket},
};

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("assinatura inválida")]
    BadSignature,
    #[error("chave pública inválida")]
    BadPublicKey,
    #[error("ticket expirado ou ainda não válido")]
    Expired,
    #[error("ticket emitido para outro dispositivo")]
    WrongDevice,
    #[error(transparent)]
    Protocol(#[from] ponte_protocol::ProtocolError),
}

/// Par de chaves Ed25519 (de um dispositivo ou do servidor).
pub struct Keypair(SigningKey);

impl Keypair {
    pub fn generate() -> Self {
        Self(SigningKey::from_bytes(&rand::random::<[u8; 32]>()))
    }

    pub fn from_secret(secret: [u8; 32]) -> Self {
        Self(SigningKey::from_bytes(&secret))
    }

    /// Segredo para persistir em disco (com permissão 0600).
    pub fn secret(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    pub fn public(&self) -> DevicePubKey {
        DevicePubKey(self.0.verifying_key().to_bytes())
    }

    /// Assina bytes arbitrários (prova de posse da chave do dispositivo).
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.0.sign(msg).to_bytes()
    }

    /// Chave privada X25519 derivada desta chave Ed25519 (para o handshake Noise).
    pub fn x25519_secret(&self) -> [u8; 32] {
        self.0.to_scalar_bytes()
    }

    pub fn sign_ticket(&self, ticket: SessionTicket) -> Result<SignedTicket, CryptoError> {
        let signature = self.0.sign(&ticket.signing_bytes()?).to_bytes();
        Ok(SignedTicket { ticket, signature })
    }
}

/// Verificação feita pelo host antes de aceitar um cliente.
///
/// Checa assinatura do servidor, janela de validade e se o ticket foi
/// emitido para este host e para o cliente que fez o handshake.
/// Confere uma assinatura feita com [`Keypair::sign`].
pub fn verify_signature(key: &DevicePubKey, msg: &[u8], signature: &[u8; 64]) -> Result<(), CryptoError> {
    let vk = VerifyingKey::from_bytes(&key.0).map_err(|_| CryptoError::BadPublicKey)?;
    vk.verify(msg, &Signature::from_bytes(signature)).map_err(|_| CryptoError::BadSignature)
}

/// Chave pública X25519 correspondente a uma chave de dispositivo Ed25519.
pub fn x25519_public(key: &DevicePubKey) -> Result<[u8; 32], CryptoError> {
    let vk = VerifyingKey::from_bytes(&key.0).map_err(|_| CryptoError::BadPublicKey)?;
    Ok(vk.to_montgomery().to_bytes())
}

pub fn verify_ticket(
    signed: &SignedTicket,
    server_key: &DevicePubKey,
    this_host: &DevicePubKey,
    peer_client: &DevicePubKey,
    now_unix: u64,
) -> Result<(), CryptoError> {
    let key = VerifyingKey::from_bytes(&server_key.0).map_err(|_| CryptoError::BadPublicKey)?;
    let sig = Signature::from_bytes(&signed.signature);
    key.verify(&signed.ticket.signing_bytes()?, &sig).map_err(|_| CryptoError::BadSignature)?;
    if !signed.ticket.is_valid_at(now_unix) {
        return Err(CryptoError::Expired);
    }
    if signed.ticket.host != *this_host || signed.ticket.client != *peer_client {
        return Err(CryptoError::WrongDevice);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ponte_protocol::ticket::Permissions;
    use uuid::Uuid;

    struct Fixture {
        server: Keypair,
        host: Keypair,
        client: Keypair,
        signed: SignedTicket,
    }

    fn fixture() -> Fixture {
        let (server, host, client) = (Keypair::generate(), Keypair::generate(), Keypair::generate());
        let ticket = SessionTicket {
            session_id: Uuid::new_v4(),
            client: client.public(),
            host: host.public(),
            permissions: Permissions::VIEW.union(Permissions::CONTROL_INPUT),
            issued_at: 1_000,
            expires_at: 1_060,
        };
        let signed = server.sign_ticket(ticket).unwrap();
        Fixture { server, host, client, signed }
    }

    #[test]
    fn valid_ticket_passes() {
        let f = fixture();
        verify_ticket(&f.signed, &f.server.public(), &f.host.public(), &f.client.public(), 1_010).unwrap();
    }

    #[test]
    fn expired_ticket_fails() {
        let f = fixture();
        let r = verify_ticket(&f.signed, &f.server.public(), &f.host.public(), &f.client.public(), 2_000);
        assert!(matches!(r, Err(CryptoError::Expired)));
    }

    #[test]
    fn tampered_ticket_fails() {
        let mut f = fixture();
        f.signed.ticket.permissions = Permissions(u32::MAX);
        let r = verify_ticket(&f.signed, &f.server.public(), &f.host.public(), &f.client.public(), 1_010);
        assert!(matches!(r, Err(CryptoError::BadSignature)));
    }

    #[test]
    fn wrong_signer_fails() {
        let f = fixture();
        let impostor = Keypair::generate();
        let r = verify_ticket(&f.signed, &impostor.public(), &f.host.public(), &f.client.public(), 1_010);
        assert!(matches!(r, Err(CryptoError::BadSignature)));
    }

    #[test]
    fn other_client_fails() {
        let f = fixture();
        let other = Keypair::generate();
        let r = verify_ticket(&f.signed, &f.server.public(), &f.host.public(), &other.public(), 1_010);
        assert!(matches!(r, Err(CryptoError::WrongDevice)));
    }

    #[test]
    fn sign_and_verify() {
        let k = Keypair::generate();
        let sig = k.sign(b"oi");
        verify_signature(&k.public(), b"oi", &sig).unwrap();
        assert!(verify_signature(&k.public(), b"oi!", &sig).is_err());
        assert!(verify_signature(&Keypair::generate().public(), b"oi", &sig).is_err());
    }

    #[test]
    fn x25519_keys_match() {
        // A pública derivada da Ed25519 tem que bater com a pública da secreta derivada.
        let k = Keypair::generate();
        let from_secret = curve25519_dalek::MontgomeryPoint::mul_base_clamped(k.x25519_secret()).to_bytes();
        assert_eq!(x25519_public(&k.public()).unwrap(), from_secret);
    }

    #[test]
    fn secret_round_trip() {
        let k = Keypair::generate();
        assert_eq!(Keypair::from_secret(k.secret()).public(), k.public());
    }

    #[test]
    fn signed_ticket_serializes() {
        let f = fixture();
        let bytes = postcard::to_stdvec(&f.signed).unwrap();
        let back: SignedTicket = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, f.signed);
        let json = serde_json_round_trip(&f.signed);
        assert_eq!(json, f.signed);
    }

    fn serde_json_round_trip(t: &SignedTicket) -> SignedTicket {
        // JSON é como o ticket chega pelo WebSocket do servidor.
        let s = serde_json::to_string(t).unwrap();
        serde_json::from_str(&s).unwrap()
    }
}
