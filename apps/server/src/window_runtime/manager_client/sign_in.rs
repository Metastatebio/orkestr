//! Provider sign-in control. Reply fields are checked closed by the HTTP layer.
use super::*;
use orkestr_v2_contracts::SignInProvider;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInCommand {
    Status,
    Start(SignInProvider),
    Code(SignInProvider, String),
    Cancel(SignInProvider),
    SignOut(SignInProvider),
}

impl ManagerClient {
    pub(crate) async fn codex_model_catalog(
        &self,
    ) -> Result<orkestr_v2_contracts::CodexModelCatalog> {
        use orkestr_v2_contracts::{launch_model_valid, CodexModelCatalog, ConversationProvider};
        let request = self.request(
            "provider_model_catalog",
            &format!("models:{}", Uuid::new_v4()),
            None,
        )?;
        let (value, _) = self
            .exchange(request, Instant::now() + std::time::Duration::from_secs(2))
            .await?;
        success_fields(&value, Some("model_catalog"))?;
        self.receipt(&value["receipt"])?;
        let mut catalog: CodexModelCatalog = serde_json::from_value(value["model_catalog"].clone())
            .map_err(|_| ManagerError::Protocol)?;
        let mut seen = std::collections::BTreeSet::new();
        catalog
            .models
            .retain(|model| launch_model_valid(&model.id) && seen.insert(model.id.clone()));
        for model in &mut catalog.models {
            model.efforts.retain(|effort| {
                ConversationProvider::Codex
                    .efforts()
                    .contains(&effort.as_str())
            });
        }
        Ok(catalog)
    }

    /// Starts the model process of one spoken question on a new socket. It ends
    /// when this end is dropped.
    pub(crate) async fn voice_ask(&self, model: &str) -> Result<UnixStream> {
        let (ours, theirs) = UnixStream::pair().map_err(|_| ManagerError::Unavailable)?;
        let theirs = theirs
            .into_std()
            .and_then(|end| end.set_nonblocking(false).map(|()| end))
            .map_err(|_| ManagerError::Unavailable)?;
        let mut request = self.request("voice_ask", &format!("voice:{}", Uuid::new_v4()), None)?;
        request["model"] = json!(model);
        let deadline = Instant::now() + std::time::Duration::from_secs(4);
        let (value, _) = self
            .exchange_with_descriptors(request, deadline, Some(&[theirs.into()]))
            .await?;
        success_fields(&value, Some("voice_ask"))?;
        self.receipt(&value["receipt"])?;
        if value["voice_ask"] != "started" {
            return Err(ManagerError::Refused);
        }
        Ok(ours)
    }

    /// One no-retry control exchange. The reply never carries a credential.
    pub async fn provider_sign_in(
        &self,
        command: SignInCommand,
        deadline: Instant,
    ) -> Result<Value> {
        let (operation, provider) = match &command {
            SignInCommand::Status => ("provider_login_status", None),
            SignInCommand::Start(provider) => ("provider_login_start", Some(*provider)),
            SignInCommand::Code(provider, _) => ("provider_login_code", Some(*provider)),
            SignInCommand::Cancel(provider) => ("provider_login_cancel", Some(*provider)),
            SignInCommand::SignOut(provider) => ("provider_signout", Some(*provider)),
        };
        let mut request = self.request(operation, &format!("sign-in:{}", Uuid::new_v4()), None)?;
        if let Some(provider) = provider {
            request["provider"] = json!(provider.as_str());
        }
        if let SignInCommand::Code(_, code) = command {
            request["code"] = json!(code);
        }
        let (value, _) = self.exchange(request, deadline).await?;
        success_fields(&value, Some("provider_login"))?;
        self.receipt(&value["receipt"])?;
        Ok(value["provider_login"].clone())
    }
}
