use super::{DispatchError, Envelope};
use reqwest::{Client, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Binding {
    pub mailbox_id: String,
    pub owner_id: String,
    pub address: String,
    pub route: String,
}

impl Binding {
    pub fn route_key(&self) -> String {
        format!("{}/{}", self.route, self.address)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Inspection {
    pub binding: Binding,
    pub dedupe_key: String,
    pub attachment_count: u8,
    pub mime_sha256: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Receipt {
    pub custody_key: String,
    pub binding: Binding,
    pub dedupe_key: String,
}

#[derive(Deserialize)]
struct Acceptance {
    acceptance: Option<Receipt>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectionRequest<'a> {
    spool_id: &'a str,
    sender: &'a str,
    recipient: &'a str,
    original_recipient: &'a str,
    expected_binding: &'a Binding,
}

pub(super) struct Legacy {
    client: Client,
    base: Url,
    token: String,
    spool: PathBuf,
}

impl Legacy {
    pub fn new(base: &str, token_path: &Path, spool: PathBuf) -> Result<Self, DispatchError> {
        let base = Url::parse(base).map_err(|_| DispatchError::Configuration)?;
        if base.scheme() != "http"
            || !matches!(base.host_str(), Some("127.0.0.1" | "[::1]"))
            || !base.username().is_empty()
            || base.password().is_some()
            || base.path() != "/"
            || base.query().is_some()
            || base.fragment().is_some()
            || !spool.is_absolute()
            || !token_path.is_absolute()
        {
            return Err(DispatchError::Configuration);
        }
        let token = std::fs::read_to_string(token_path)?.trim().to_owned();
        if token.is_empty() || token.len() > 4096 || token.bytes().any(|b| !b.is_ascii_graphic()) {
            return Err(DispatchError::Configuration);
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12))
            .build()
            .map_err(|_| DispatchError::Configuration)?;
        Ok(Self {
            client,
            base,
            token,
            spool,
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        route: &str,
        query: &[(&str, &str)],
        body: Option<&impl Serialize>,
    ) -> Result<T, DispatchError> {
        let url = self
            .base
            .join(route)
            .map_err(|_| DispatchError::Configuration)?;
        let mut request = if let Some(body) = body {
            self.client.post(url).json(body)
        } else {
            self.client.get(url)
        };
        request = request.bearer_auth(&self.token).query(query);
        let response = request.send().await.map_err(|_| DispatchError::Legacy)?;
        if !response.status().is_success() {
            return Err(DispatchError::Legacy);
        }
        response.json().await.map_err(|_| DispatchError::Legacy)
    }

    pub async fn lookup(&self, address: &str) -> Result<Binding, DispatchError> {
        #[derive(Deserialize)]
        struct Lookup {
            found: bool,
            binding: Option<Binding>,
        }
        let result: Lookup = self
            .call("api/mailboxes/lookup", &[("address", address)], None::<&()>)
            .await?;
        result
            .binding
            .filter(|binding| result.found && binding.address.eq_ignore_ascii_case(address))
            .ok_or(DispatchError::Binding)
    }

    pub async fn stage(&self, raw: &[u8]) -> Result<Spool, DispatchError> {
        let id = format!("mail-{}.eml", uuid::Uuid::new_v4());
        let path = self.spool.join(&id);
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .await?;
        let spool = Spool { id, path };
        file.write_all(raw).await?;
        // Postfix retains its queue item. This is only an attempt-local copy.
        file.flush().await?;
        file.set_permissions(std::fs::Permissions::from_mode(0o660))
            .await?;
        Ok(spool)
    }

    pub async fn inspect(
        &self,
        spool: &Spool,
        envelope: &Envelope,
        binding: &Binding,
    ) -> Result<Inspection, DispatchError> {
        self.call(
            "api/mailboxes/inspect-spool",
            &[],
            Some(&spool.request(envelope, binding)),
        )
        .await
    }

    pub async fn accept(
        &self,
        spool: &Spool,
        envelope: &Envelope,
        expected: &Receipt,
        mime_sha256: &str,
    ) -> Result<(), DispatchError> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Ingest<'a> {
            #[serde(flatten)]
            inspected: InspectionRequest<'a>,
            custody_key: &'a str,
            expected_dedupe_key: &'a str,
            expected_mime_sha256: &'a str,
        }
        if let Some(receipt) = self.acceptance(&expected.custody_key).await? {
            return if &receipt == expected {
                Ok(())
            } else {
                Err(DispatchError::Binding)
            };
        }
        let response: Acceptance = self
            .call(
                "api/mailboxes/ingest-spool",
                &[],
                Some(&Ingest {
                    inspected: spool.request(envelope, &expected.binding),
                    custody_key: &expected.custody_key,
                    expected_dedupe_key: &expected.dedupe_key,
                    expected_mime_sha256: mime_sha256,
                }),
            )
            .await?;
        if response.acceptance.as_ref() != Some(expected) {
            return Err(DispatchError::Legacy);
        }
        Ok(())
    }

    pub async fn acceptance(&self, key: &str) -> Result<Option<Receipt>, DispatchError> {
        let result: Acceptance = self
            .call(
                "api/mailboxes/acceptance",
                &[("custodyKey", key)],
                None::<&()>,
            )
            .await?;
        Ok(result.acceptance)
    }
}

pub(super) struct Spool {
    id: String,
    path: PathBuf,
}

impl Spool {
    fn request<'a>(
        &'a self,
        envelope: &'a Envelope,
        binding: &'a Binding,
    ) -> InspectionRequest<'a> {
        InspectionRequest {
            spool_id: &self.id,
            sender: &envelope.sender,
            recipient: &envelope.recipient,
            original_recipient: &envelope.original_recipient,
            expected_binding: binding,
        }
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
