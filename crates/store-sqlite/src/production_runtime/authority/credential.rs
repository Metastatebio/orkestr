//! The supervisor's own credential.
use super::*;

impl Store {
    pub(crate) fn supervisor_credential(&self, credential: &str) -> Result<()> {
        if credential.len() != 64
            || !credential.bytes().all(|b| b.is_ascii_hexdigit())
            || crate::digest(credential) != self.context()?.token_hash
        {
            return Err(RuntimeStoreError::Unauthorized);
        }
        Ok(())
    }
}
