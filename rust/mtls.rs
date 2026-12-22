use reqwest::Identity;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

type Result<T> = io::Result<T>;

/// Explicitly configured PEM inputs are local operator files. Keep a generous
/// bound while preventing an accidental or replaced path from allocating
/// without limit. Cert and key files each use this cap.
pub(crate) const MAX_MTLS_PEM_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Read a PEM file through one open handle and reject growth beyond `max_bytes`.
/// Symlink following matches the existing `std::fs::read` behavior.
pub(crate) fn read_pem_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PEM path is not a regular file",
        ));
    }
    if metadata.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("PEM file exceeded the {max_bytes}-byte limit"),
        ));
    }
    read_pem_bytes_bounded(file, max_bytes)
}

fn read_pem_bytes_bounded(reader: impl Read, max_bytes: u64) -> Result<Vec<u8>> {
    let read_limit = max_bytes
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "PEM size limit overflow"))?;
    usize::try_from(read_limit)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "PEM size limit is too large"))?;
    let mut bytes = Vec::new();
    reader.take(read_limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("PEM file exceeded the {max_bytes}-byte limit"),
        ));
    }
    Ok(bytes)
}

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
        let contents =
            read_pem_file_bounded(Path::new(path), MAX_MTLS_PEM_FILE_BYTES).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("could not read CLAUDE_CODE_CLIENT_CERT at {path}: {error}"),
                )
            })?;
        pem.extend(contents);
        pem.push(b'\n');
    }
    if let Some(path) = key_path {
        let contents =
            read_pem_file_bounded(Path::new(path), MAX_MTLS_PEM_FILE_BYTES).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("could not read CLAUDE_CODE_CLIENT_KEY at {path}: {error}"),
                )
            })?;
        pem.extend(contents);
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

#[cfg(test)]
mod bounded_pem_tests {
    use super::*;
    use std::io::Cursor;

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buffer)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    #[test]
    fn bounded_pem_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        assert_eq!(
            read_pem_bytes_bounded(Cursor::new(b"1234"), 4).unwrap(),
            b"1234"
        );
        let error = read_pem_bytes_bounded(Cursor::new(b"12345"), 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn bounded_pem_reader_consumes_at_most_limit_plus_one() {
        let mut reader = CountingReader {
            inner: Cursor::new(vec![b'x'; 1024 * 1024]),
            bytes_read: 0,
        };
        assert!(read_pem_bytes_bounded(&mut reader, 7).is_err());
        assert_eq!(reader.bytes_read, 8);
    }

    #[test]
    fn bounded_pem_file_reader_accepts_exact_limit_and_rejects_oversized_file() {
        let directory = tempfile::tempdir().expect("synthetic PEM directory");
        let path = directory.path().join("ca.pem");
        std::fs::write(&path, b"pem").unwrap();
        assert_eq!(read_pem_file_bounded(&path, 3).unwrap(), b"pem");

        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(4).unwrap();
        let error = read_pem_file_bounded(&path, 3).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn empty_configured_mtls_path_is_still_an_error() {
        assert!(mtls_identity_from_paths(Some(""), None).is_err());
    }
}
