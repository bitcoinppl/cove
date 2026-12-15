//! Certificate trust for nodes whose certificate the bundled webpki roots can't verify, such
//! as a self-hosted Electrum server with a self-signed certificate

use std::{fmt, str::FromStr, sync::Arc};

use parking_lot::Mutex;
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sha2::{Digest as _, Sha256};

/// How a node's TLS certificate is verified when the node doesn't use the bundled webpki roots
///
/// A node without one is verified against the webpki roots, as every node was before
#[derive(
    Debug, Clone, Copy, Hash, Eq, PartialEq, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum TlsTrust {
    /// Accept exactly one leaf certificate, the one the user confirmed
    ///
    /// The host name and expiry aren't checked: the certificate is trusted because the user chose
    /// it, not because an authority vouched for it, and self-hosted servers reached by IP address
    /// often have no matching name. The handshake signature is still verified, so the server
    /// must hold the pinned certificate's private key
    PinnedCertificate { fingerprint: CertificateFingerprint },
}

/// SHA-256 of a certificate's DER encoding
///
/// Crosses to Swift and Kotlin, and is saved, as colon separated uppercase hex, the form
/// `openssl x509 -fingerprint -sha256` prints, so the user can compare it with their server's
#[derive(Clone, Copy, Hash, Eq, PartialEq)]
pub struct CertificateFingerprint([u8; 32]);

#[derive(Debug, thiserror::Error)]
#[error("a certificate fingerprint is 32 colon separated hex bytes")]
pub struct ParseFingerprintError;

impl CertificateFingerprint {
    pub fn of(certificate: &CertificateDer<'_>) -> Self {
        Self(Sha256::digest(certificate.as_ref()).into())
    }
}

impl fmt::Display for CertificateFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(":")?;
            }

            write!(f, "{byte:02X}")?;
        }

        Ok(())
    }
}

impl fmt::Debug for CertificateFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertificateFingerprint({self})")
    }
}

impl FromStr for CertificateFingerprint {
    type Err = ParseFingerprintError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut bytes = [0u8; 32];
        let mut parts = text.split(':');

        for byte in &mut bytes {
            let part = parts.next().ok_or(ParseFingerprintError)?;
            if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ParseFingerprintError);
            }

            *byte = u8::from_str_radix(part, 16).map_err(|_| ParseFingerprintError)?;
        }

        if parts.next().is_some() {
            return Err(ParseFingerprintError);
        }

        Ok(Self(bytes))
    }
}

impl serde::Serialize for CertificateFingerprint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for CertificateFingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

uniffi::custom_type!(CertificateFingerprint, String, {
    lower: |fingerprint| fingerprint.to_string(),
    try_lift: |text| Ok(text.parse()?),
});

/// The ring provider, owned here instead of read from the process default, so the configs don't
/// depend on bootstrap having installed one
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A rustls config that trusts exactly what `trust` describes and nothing else
pub(crate) fn client_config(trust: TlsTrust) -> ClientConfig {
    let provider = provider();
    let verifier = match trust {
        TlsTrust::PinnedCertificate { fingerprint } => {
            PinnedCertificate { expected: fingerprint, provider: provider.clone() }
        }
    };

    config_with_verifier(provider, Arc::new(verifier))
}

/// A config that reads the server's certificate into `capture` without judging it
///
/// The certificate is only shown to the user to compare with their server, and the connection
/// carries no traffic. Someone in the path can present their own certificate here, which is why
/// the user confirms the fingerprint before it's pinned
pub(crate) fn capture_config(capture: Arc<CapturedCertificate>) -> ClientConfig {
    config_with_verifier(capture.provider.clone(), capture)
}

fn config_with_verifier(
    provider: Arc<CryptoProvider>,
    verifier: Arc<dyn ServerCertVerifier>,
) -> ClientConfig {
    ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the ring provider supports the default protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth()
}

/// Records the leaf certificate a server presents, see [`capture_config`]
#[derive(Debug)]
pub(crate) struct CapturedCertificate {
    certificate: Mutex<Option<CertificateDer<'static>>>,
    provider: Arc<CryptoProvider>,
}

impl CapturedCertificate {
    pub(crate) fn new() -> Self {
        Self { certificate: Mutex::new(None), provider: provider() }
    }

    pub(crate) fn take(&self) -> Option<CertificateDer<'static>> {
        self.certificate.lock().take()
    }
}

impl ServerCertVerifier for CapturedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.certificate.lock() = Some(end_entity.clone().into_owned());
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Trusts the one leaf certificate whose fingerprint matches, see [`TlsTrust::PinnedCertificate`]
#[derive(Debug)]
struct PinnedCertificate {
    expected: CertificateFingerprint,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if CertificateFingerprint::of(end_entity) == self.expected {
            return Ok(ServerCertVerified::assertion());
        }

        // a certificate error, so callers can tell a changed certificate from a node that
        // couldn't be reached
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::ApplicationVerificationFailure,
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_display_as_colon_separated_uppercase_hex() {
        let mut bytes = [0u8; 32];
        bytes[0] = 0xAB;
        bytes[1] = 0x01;
        bytes[31] = 0xFF;

        let text = CertificateFingerprint(bytes).to_string();

        assert!(text.starts_with("AB:01:00:"), "{text}");
        assert!(text.ends_with(":00:FF"), "{text}");
        assert_eq!(text.len(), 32 * 3 - 1);
    }

    #[test]
    fn fingerprints_parse_back_from_their_display_form() {
        let fingerprint = CertificateFingerprint([0x5A; 32]);

        assert_eq!(fingerprint.to_string().parse::<CertificateFingerprint>().unwrap(), fingerprint);
        assert_eq!(
            fingerprint.to_string().to_lowercase().parse::<CertificateFingerprint>().unwrap(),
            fingerprint
        );
    }

    #[test]
    fn text_that_is_not_a_sha256_fingerprint_is_rejected() {
        let full = CertificateFingerprint([0x01; 32]).to_string();

        for text in [
            "",
            "hunter2",
            &full[..full.len() - 3],
            &format!("{full}:01"),
            &full.replace(':', ""),
            &full.replacen("01", "0G", 1),
            &full.replacen("01", "+A", 1),
        ] {
            assert!(text.parse::<CertificateFingerprint>().is_err(), "{text:?} parsed");
        }
    }

    #[test]
    fn a_pinned_certificate_is_saved_as_its_display_form() {
        let fingerprint = CertificateFingerprint([0x07; 32]);
        let trust = TlsTrust::PinnedCertificate { fingerprint };

        let json = serde_json::to_value(trust).unwrap();

        assert_eq!(
            json,
            serde_json::json!({ "PinnedCertificate": { "fingerprint": fingerprint.to_string() } })
        );
        assert_eq!(serde_json::from_value::<TlsTrust>(json).unwrap(), trust);
    }

    #[test]
    fn a_fingerprint_is_the_sha256_of_the_der_encoding() {
        let certificate = CertificateDer::from(b"not really a certificate".to_vec());
        let expected: [u8; 32] = Sha256::digest(b"not really a certificate").into();

        assert_eq!(CertificateFingerprint::of(&certificate), CertificateFingerprint(expected));
    }
}
