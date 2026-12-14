use reqwest::Identity;
use std::io;

type Result<T> = io::Result<T>;

/// Legacy `getMTLSConfig` (`src/utils/mtls.ts:17-64`): read the client cert
/// and key named by `CLAUDE_CODE_CLIENT_CERT` / `CLAUDE_CODE_CLIENT_KEY` and
/// hand them to the TLS stack. Returns `None` when neither is set.
///
/// rustls takes cert and key as one PEM blob; legacy's separate passphrase
/// field has no rustls equivalent in this build. A configured identity that
/// rustls cannot parse is an error, as is a missing or unreadable file.
/// Neither case may silently fall back to a client without the requested
/// certificate.
pub(crate) fn mtls_identity() -> Result<Option<Identity>> {
    let cert = std::env::var("CLAUDE_CODE_CLIENT_CERT").ok();
    let key = std::env::var("CLAUDE_CODE_CLIENT_KEY").ok();
    mtls_identity_from_paths(cert.as_deref(), key.as_deref())
}

/// Pure file-reading half of [`mtls_identity`], testable without env mutation.
pub(crate) fn mtls_identity_from_paths(
    cert_path: Option<&str>,
    key_path: Option<&str>,
) -> Result<Option<Identity>> {
    if cert_path.is_none() && key_path.is_none() {
        return Ok(None);
    }
    let mut pem = Vec::new();
    if let Some(path) = cert_path {
        pem.extend(
            std::fs::read(path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("could not read CLAUDE_CODE_CLIENT_CERT at {path}: {error}"),
                )
            })?,
        );
        pem.push(b'\n');
    }
    if let Some(path) = key_path {
        pem.extend(
            std::fs::read(path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("could not read CLAUDE_CODE_CLIENT_KEY at {path}: {error}"),
                )
            })?,
        );
        pem.push(b'\n');
    }
    let configured = [
        cert_path.map(|path| format!("CLAUDE_CODE_CLIENT_CERT at {path}")),
        key_path.map(|path| format!("CLAUDE_CODE_CLIENT_KEY at {path}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" and ");
    Identity::from_pem(&pem).map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("could not parse mTLS identity from {configured}: {error}"),
        )
    })
}
