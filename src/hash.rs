//! A helper modeule to build sha256 strings
use std::fmt::Write as _;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Read;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path as StdPath;

use sha2::Digest;
use sha2::Sha256;

use crate::errors::Error;

/// Trait for constructing a `Sha256` digest context from various inputs.
///
/// Implementors provide an async method to build an initialized `Sha256`
/// context. A default helper `sha256_update` is provided which updates the
/// context with a slice of bytes.
pub trait Sha256Builder {
    /// Build and return a `Sha256` digest context for `self`.
    fn sha256_build(&self) -> impl std::future::Future<Output = Result<Sha256, Error>> + Send;

    /// Update the provided `context` with `data` bytes.
    ///
    /// This default implementation simply feeds `data` into the context and
    /// returns `Ok(())`. Implementors may override it if special handling is
    /// required.
    fn sha256_update(
        &self,
        data: &[u8],
        context: &mut Sha256,
    ) -> impl std::future::Future<Output = Result<(), Error>> + Send {
        async move {
            context.update(data);
            Ok(())
        }
    }
}

/// Convert a completed `Sha256` digest context into a hex-encoded string.
pub trait Sha256String {
    /// Consume the `Sha256` context and return the hex string representation
    /// of the digest (lowercase hex).
    fn sha256_string(self) -> impl std::future::Future<Output = Result<String, Error>> + Send;
}

pub(crate) fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

impl Sha256String for Sha256 {
    async fn sha256_string(self) -> Result<String, Error> {
        Ok(encode_hex_lower(&self.finalize()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Sha256Builder for &StdPath {
    async fn sha256_build(&self) -> Result<Sha256, Error> {
        let path = self.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<Sha256, Error> {
            let mut file = std::fs::File::open(&path).map_err(|e| Error::Read {
                what: path.to_string_lossy().to_string(),
                how: e.to_string(),
            })?;
            let mut context = Sha256::new();
            let mut buffer = [0_u8; 1024 * 1024];

            loop {
                let bytes_read = file.read(&mut buffer).map_err(|e| Error::Read {
                    what: path.to_string_lossy().to_string(),
                    how: e.to_string(),
                })?;

                if bytes_read == 0 {
                    break;
                }
                context.update(&buffer[..bytes_read]);
            }
            Ok(context)
        })
        .await
        .map_err(|e| Error::Read {
            what: self.to_string_lossy().to_string(),
            how: e.to_string(),
        })?
    }
}

/// `Sha256Builder` implementation for byte slices. Builds a digest context
/// from the provided in-memory bytes.
impl Sha256Builder for &[u8] {
    async fn sha256_build(&self) -> Result<Sha256, Error> {
        let mut context = Sha256::new();
        self.sha256_update(self, &mut context).await?;
        Ok(context)
    }
}

// (impl for &[u8] moved above with documentation)
