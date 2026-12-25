//! Drive the outputs whose source already lives in Core: conversation posts
//! and timer digests.
//!
//! Each pass reads the pending rows the adapter would poll, renders them
//! through the adapter export stage and the relay stage, queues them and
//! only then marks the source delivered. A binding whose sender Core does not
//! own fails the enqueue with `Fenced`; the pass stops, leaves every row
//! pending for the adapter and alerts the refused check.

use super::adapter_exports::{self, Audience, ExportIdentity, NeedsYouFooter, PseudoExport};
use super::documents::DocumentStore;
use super::fence_alerts::{self, Stage};
use super::kinds::{self, Kind};
use super::producer::{self, Document, Output};
use super::relay::{self, ChunkInput, Delivery, Entry};
use super::reply_files::{self, CoreStaging, FilePolicy, Prepared};
use crate::message_attachments::ExportDir;
use crate::whatsapp::rendering::{DebugFooter, FooterDelivery, ObservedAgent};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::{
    AttachmentReference, ConversationId, ConversationPost, ConversationSettings, OwnerId,
    RenderedReply,
};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::SendScope, AutomaticReplyProducer, PostListing, Store,
};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

/// `worker.POST_PAGE` and the digest page the adapter reads.
pub const POST_PAGE: u16 = 20;
pub const DIGEST_PAGE: u16 = 20;

/// What one post or digest pass did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SourceReport {
    /// Sources queued (or silently acknowledged) and marked delivered.
    pub taken: usize,
    /// The route or an enqueue was refused (and alerted); the rest of the
    /// sources stay pending.
    pub fenced: bool,
}

/// The relay settings of the binding's group.
#[derive(Clone, Debug)]
pub struct RelaySettings {
    /// Relay config `replyPrefix`.
    pub reply_prefix: String,
    /// [`relay::reply_limit`] of the relay config.
    pub limit: usize,
    /// Relay config `appendDebugFooter`.
    pub append_debug_footer: bool,
    /// The thread is tenant isolated or suppresses the footer.
    pub footer_suppressed: bool,
}

#[derive(Debug)]
pub enum SourceError {
    /// The source rows could not be read or marked delivered.
    Source,
    /// The egress store refused the output.
    Store(RuntimeStoreError),
    /// The output needs a delivery Core does not produce yet.
    Unsupported(&'static str),
}

impl From<RuntimeStoreError> for SourceError {
    fn from(error: RuntimeStoreError) -> Self {
        Self::Store(error)
    }
}

/// One Core-owned binding and the snapshots its outputs render with.
#[derive(Clone)]
pub struct Binding<'a> {
    /// Owner-scoped reads and delivery marks.
    pub store: &'a Store,
    /// The automatic reply producer's store handle.
    pub producer_store: &'a Store,
    pub credential: &'a str,
    pub producer: &'a AutomaticReplyProducer,
    pub scope: SendScope,
    pub owner: OwnerId,
    pub conversation: ConversationId,
    pub audience: Audience,
    /// The routine footer setting (`Ledger.routine_footer`).
    pub routine: bool,
    /// Where the goal footer line comes from; read through
    /// [`Binding::goals_line`].
    pub goals: GoalsLine,
    pub settings: ConversationSettings,
    /// The conversation's provider and model for digest footers.
    pub agent: ExportIdentity,
    pub relay: RelaySettings,
    pub footer: DebugFooter,
    /// Where a reply document's delivery copy goes; without it an output that
    /// needs a document fails `Unsupported("reply_document_export_unavailable")`.
    pub attachment_export: Option<&'a ExportDir>,
    /// The binding's work-notice gate (relay work notices on, verified
    /// owner-only chat, `progress_updates` and `deep_heartbeat`). A
    /// coordinator background post is queued only through it, and the sender
    /// sends it only after [`super::work_notices::admit_background_post`].
    pub work_notices: bool,
}

/// Where a binding's goal footer line comes from.
#[derive(Clone, Debug)]
pub enum GoalsLine {
    /// A line the caller composed, already passed through the export scrub.
    Fixed(Option<String>),
    /// The ledger's goals summary, read at most once per binding pass and
    /// only when an output that carries the line is rendered.
    Ledger(Arc<OnceCell<Option<String>>>),
}

impl GoalsLine {
    /// A fresh ledger read for one binding pass.
    pub fn ledger() -> Self {
        Self::Ledger(Arc::new(OnceCell::new()))
    }
}

/// How long a final waits for the goals summary (`goals_footer.TIMEOUT_S`).
const GOALS_TIMEOUT: Duration = Duration::from_millis(1500);

/// The relay entries as text parts and the trailing document, if any.
pub fn split_entries(entries: Vec<Entry>) -> (Vec<String>, Option<Document>) {
    let mut parts = Vec::with_capacity(entries.len());
    let mut document = None;
    for entry in entries {
        match entry {
            Entry::Text(text) => parts.push(text),
            Entry::Document { filename, text, .. } => document = Some(Document { filename, text }),
        }
    }
    (parts, document)
}

/// `postAuthor` as V1 keeps it on a materialized pseudo parent.
fn v1_post_author(author: Option<&str>) -> &str {
    author
        .filter(|author| matches!(*author, "coordinator" | "operator" | "assistant_question"))
        .unwrap_or_default()
}

impl Binding<'_> {
    fn footer_text(&self, export: &PseudoExport, delivery: Delivery) -> Option<String> {
        if !self.relay.append_debug_footer || self.relay.footer_suppressed {
            return None;
        }
        if export.notice || delivery == Delivery::RouterUpdate {
            return Some(self.footer.block(None));
        }
        let identity = &export.identity;
        let observed = identity.provider.is_some() || identity.model.is_some();
        let agent = ObservedAgent {
            provider: identity.provider.as_deref(),
            model: identity.model.as_deref(),
            effort: identity.observed_reasoning_effort.as_deref(),
            coordinator: identity.layer.as_deref() == Some("coordinator"),
            deep_run: identity.identity_source.as_deref() == Some("run")
                && identity.layer.as_deref() == Some("deep"),
            observed_on_post: identity.identity_source.as_deref() == Some("post") && observed,
            post_label: Some(export.parent.label.as_str()),
        };
        let delivery = if delivery == Delivery::Progress {
            FooterDelivery::Update
        } else {
            FooterDelivery::Final
        };
        Some(self.footer.block(Some((agent, delivery))))
    }

    /// The relay's timer path for one pseudo timer export. `None` when the
    /// relay sends nothing (a `NO_REPLY` answer).
    pub fn pseudo_timer_output(
        &self,
        kind: &'static Kind,
        export: &PseudoExport,
    ) -> Result<Option<Output>, SourceError> {
        self.timer_output(kind, export, true)
    }

    /// [`Self::pseudo_timer_output`] without the debug footer, for a line
    /// that must stay one line.
    pub fn plain_timer_output(
        &self,
        kind: &'static Kind,
        export: &PseudoExport,
    ) -> Result<Option<Output>, SourceError> {
        self.timer_output(kind, export, false)
    }

    fn timer_output(
        &self,
        kind: &'static Kind,
        export: &PseudoExport,
        debug_footer: bool,
    ) -> Result<Option<Output>, SourceError> {
        // The timer path skips a silent or blank answer and joins the raw text.
        let trimmed = relay::trim_js(&export.text);
        if trimmed.is_empty() || trimmed == "NO_REPLY" {
            return Ok(None);
        }
        let label = relay::timer_label(&export.parent.label);
        let author = v1_post_author(export.parent.post_author.as_deref());
        let delivery = relay::delivery_type(label, &export.parent.timer_source_id, author);
        let header = relay::header(label, &export.parent.timer_source_id);
        let text = relay::timer_text(&header, &export.text);
        let footer = debug_footer
            .then(|| self.footer_text(export, delivery))
            .flatten();
        let message_id = export.id.to_string();
        let entries = relay::chunks(&ChunkInput {
            text: &text,
            delivery,
            reply_prefix: &self.relay.reply_prefix,
            limit: self.relay.limit,
            strip_footer: true,
            footer: footer.as_deref(),
            message_id: Some(&message_id),
        })
        .map_err(|_| SourceError::Unsupported("group_footer_too_large"))?;
        let (parts, document) = split_entries(entries);
        if parts.is_empty() {
            return Ok(None);
        }
        Ok(Some(Output {
            kind,
            export_id: export.id,
            parts,
            quote: None,
            document,
        }))
    }

    /// The goal footer line for an output rendered now: `None` unless the
    /// routine footer is on. A ledger line is composed from the goals
    /// summary through the export scrub, once per binding pass; a summary
    /// that is unavailable, late or empty gives no line, as in the adapter.
    pub async fn goals_line(&self) -> Option<String> {
        if !self.routine {
            return None;
        }
        match &self.goals {
            GoalsLine::Fixed(line) => line.clone(),
            GoalsLine::Ledger(cell) => cell.get_or_init(|| self.read_goals_line()).await.clone(),
        }
    }

    async fn read_goals_line(&self) -> Option<String> {
        let read = self.store.ledger_whatsapp_goals_summary(
            self.credential,
            &self.owner,
            &self.conversation,
        );
        let summary = tokio::time::timeout(GOALS_TIMEOUT, read)
            .await
            .ok()?
            .ok()??;
        let audience = self.audience;
        let line = super::goals_footer::compose(&(&summary).into(), &|text: &str| {
            adapter_exports::scrub(text, audience)
        });
        (!line.is_empty()).then_some(line)
    }

    /// Core sends for this binding; otherwise every source stays pending and
    /// the refused check is alerted ([`fence_alerts`]).
    pub async fn core_sends(&self) -> Result<bool, SourceError> {
        match self
            .producer_store
            .whatsapp_core_route(self.credential, self.producer, &self.scope)
            .await
        {
            Ok(()) => {
                fence_alerts::open(&self.scope.binding_id, Stage::Route);
                Ok(true)
            }
            Err(RuntimeStoreError::Fenced) => {
                self.fenced(Stage::Route).await;
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Alert a `Fenced` refusal of this binding at `stage`.
    pub async fn fenced(&self, stage: Stage) {
        fence_alerts::fenced(
            self.producer_store,
            self.credential,
            self.producer,
            &self.scope,
            stage,
        )
        .await;
    }

    /// Whether the output's first group is already queued under its source
    /// identity (its effect). A source whose delivery mark did not commit is
    /// adopted this way instead of being rendered again: a new render carries
    /// a new live footer and cursor, which the export plan refuses.
    async fn already_queued(&self, output: &Output) -> Result<bool, SourceError> {
        let Some(identity) = output.identities().into_iter().next() else {
            return Ok(false);
        };
        match self
            .producer_store
            .whatsapp_egress_outputs(
                self.credential,
                self.producer,
                &self.scope,
                &[output.effect(&identity)],
            )
            .await
        {
            Ok(records) => Ok(!records.is_empty()),
            // The enqueue below meets the same fence and alerts it.
            Err(RuntimeStoreError::Fenced) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The reply-file step for `text`: its marker lines leave, the files
    /// that go are returned and every other one is named after the text.
    pub async fn reply_files(
        &self,
        export_root: Option<&Path>,
        policy: FilePolicy,
        text: &str,
    ) -> orkestr_v2_application::runtime::Result<Prepared> {
        let mut staging = CoreStaging {
            store: self.store,
            credential: self.credential,
            owner: &self.owner,
            conversation: &self.conversation,
            export_root,
        };
        reply_files::prepare(text, &self.conversation, policy, &mut staging).await
    }

    fn files_root(&self) -> Option<&Path> {
        self.attachment_export.map(|export| export.dir.as_path())
    }

    /// [`Self::reply_files`] for a post or digest.
    async fn source_files(
        &self,
        text: &str,
    ) -> Result<(String, Vec<AttachmentReference>), SourceError> {
        let policy = FilePolicy {
            enabled: true,
            attachments: true,
        };
        let prepared = self.reply_files(self.files_root(), policy, text).await?;
        Ok(prepared.into_parts())
    }

    async fn queue(
        &self,
        output: Option<Output>,
        files: &[AttachmentReference],
    ) -> Result<bool, SourceError> {
        let Some(output) = output else {
            return Ok(true);
        };
        if self.already_queued(&output).await? {
            return Ok(true);
        }
        if !files.is_empty() {
            let root = self.files_root();
            let queued = super::observer::action::enqueue_with_files(self, root, &output, files);
            return self.queued(queued.await).await;
        }
        let document = match (&output.document, self.attachment_export) {
            (None, _) => None,
            (Some(_), None) => {
                return Err(SourceError::Unsupported(
                    "reply_document_export_unavailable",
                ))
            }
            (Some(_), Some(export)) => {
                if !self.core_sends().await? {
                    return Ok(false);
                }
                let documents = DocumentStore {
                    store: self.store,
                    credential: self.credential,
                    owner: &self.owner,
                    conversation: &self.conversation,
                    export,
                };
                documents
                    .file_part(&output, &output.document_effect())
                    .await?
            }
        };
        let queued = producer::enqueue_with_document(
            self.producer_store,
            self.credential,
            self.producer,
            &self.scope,
            &output,
            document,
        )
        .await;
        self.queued(queued).await
    }

    /// The outcome of an enqueue; a refused one is alerted.
    async fn queued(
        &self,
        outcome: orkestr_v2_application::runtime::Result<Vec<String>>,
    ) -> Result<bool, SourceError> {
        match outcome {
            Ok(_) => {
                fence_alerts::open(&self.scope.binding_id, Stage::Enqueue);
                Ok(true)
            }
            Err(RuntimeStoreError::Fenced) => {
                self.fenced(Stage::Enqueue).await;
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn post_kind(post: &ConversationPost) -> &'static Kind {
        let id = match post.author.as_str() {
            "coordinator"
                if post
                    .request_key
                    .starts_with("codex-coordinator-background-") =>
            {
                "post_work_status"
            }
            "coordinator" => "post_coordinator",
            "operator" => "post_operator",
            _ => "post_agent",
        };
        kinds::kind(id).expect("registered post kind")
    }

    /// Queue pending conversation posts in order and mark each delivered
    /// once queued. Returns how many posts were taken over.
    pub async fn drive_posts(&self) -> Result<usize, SourceError> {
        Ok(self.drive_posts_report().await?.taken)
    }

    /// [`Self::drive_posts`], also reporting a refused route or enqueue.
    pub async fn drive_posts_report(&self) -> Result<SourceReport, SourceError> {
        let mut report = SourceReport::default();
        if !self.core_sends().await? {
            report.fenced = true;
            return Ok(report);
        }
        let posts = self
            .store
            .conversation_posts(
                self.credential,
                &self.owner,
                &self.conversation,
                PostListing::Pending,
                POST_PAGE,
            )
            .await
            .map_err(|_| SourceError::Source)?;
        for post in posts {
            let kind = Self::post_kind(&post);
            // A conversation can have several chats: only the one the file was
            // sent to gets its notice. A disabled one never will, so the
            // notice then stays in the app.
            let file_binding = self
                .store
                .whatsapp_file_post_binding(&self.conversation.to_string(), &post.request_key)
                .await?;
            if let Some((binding, enabled)) = &file_binding {
                if !enabled {
                    self.store
                        .deliver_conversation_post(
                            self.credential,
                            &self.owner,
                            &self.conversation,
                            post.id,
                        )
                        .await
                        .map_err(|_| SourceError::Source)?;
                    continue;
                }
                if *binding != self.scope.binding_id {
                    continue;
                }
            }
            if kind.id == "post_work_status" && !self.work_notices {
                // The adapter exports it but never lists it while work
                // notices are off: it is never sent.
                self.store
                    .deliver_conversation_post(
                        self.credential,
                        &self.owner,
                        &self.conversation,
                        post.id,
                    )
                    .await
                    .map_err(|_| SourceError::Source)?;
                report.taken += 1;
                continue;
            }
            if kind.status.blocks_switch() && kind.id != "post_work_status" {
                return Ok(report);
            }
            let footer_for = |text: &str| {
                let text = text.to_owned();
                async move {
                    self.store
                        .ledger_whatsapp_footer(
                            self.credential,
                            &self.owner,
                            &self.conversation,
                            &text,
                        )
                        .await
                        .ok()
                        .flatten()
                }
            };
            let needs_you = if post.include_needs_you_footer {
                footer_for(&post.text).await.map(|footer| NeedsYouFooter {
                    text: Some(footer.text),
                    work: footer.work,
                })
            } else {
                None
            };
            let thread_work = if !post.include_needs_you_footer
                && crate::conversation::conversation_posts_http::coordinator_work(&post)
            {
                footer_for("").await.and_then(|footer| footer.work)
            } else {
                None
            };
            let id = post.id;
            let (text, files) = self.source_files(&post.text).await?;
            // `Ledger.post` adds the goals line to every post but a question,
            // an operator note and a work-status notice.
            let goals = if kind.id == "post_work_status"
                || matches!(post.author.as_str(), "assistant_question" | "operator")
            {
                None
            } else {
                self.goals_line().await
            };
            let export = adapter_exports::post(
                &adapter_exports::Post {
                    id,
                    author: post.author.as_str(),
                    label: Some(post.label.as_str()),
                    text: &text,
                    provider: post.provider.as_deref(),
                    model: post.model.as_deref(),
                    reasoning_effort: post.reasoning_effort.as_deref(),
                    request_key: Some(post.request_key.as_str()),
                    include_needs_you_footer: post.include_needs_you_footer,
                    needs_you_footer: needs_you.as_ref(),
                    thread_work: thread_work.as_deref(),
                },
                self.audience,
                self.routine,
                goals.as_deref(),
            );
            let mut output = self.pseudo_timer_output(kind, &export)?;
            if file_binding.is_some() {
                // A bare line, like the one for a file refused before its upload.
                if let Some(output) = &mut output {
                    output.parts = vec![post.text.clone()];
                }
            }
            if !self.queue(output, &files).await? {
                report.fenced = true;
                return Ok(report);
            }
            self.store
                .deliver_conversation_post(self.credential, &self.owner, &self.conversation, id)
                .await
                .map_err(|_| SourceError::Source)?;
            report.taken += 1;
        }
        Ok(report)
    }

    /// Queue pending timer digests after Core's reply settings and
    /// acknowledge each once queued (a silent digest is acknowledged too).
    pub async fn drive_digests(&self) -> Result<usize, SourceError> {
        Ok(self.drive_digests_report().await?.taken)
    }

    /// [`Self::drive_digests`], also reporting a refused route or enqueue.
    pub async fn drive_digests_report(&self) -> Result<SourceReport, SourceError> {
        let mut report = SourceReport::default();
        if !self.core_sends().await? {
            report.fenced = true;
            return Ok(report);
        }
        let digests = self
            .store
            .pending_timer_digests(
                self.credential,
                &self.owner,
                &self.conversation,
                DIGEST_PAGE,
            )
            .await
            .map_err(|_| SourceError::Source)?;
        let kind = kinds::kind("digest").expect("registered digest kind");
        for digest in digests {
            let rendered = match self.settings.render_reply(&digest.text) {
                RenderedReply::Deliver { text } => Some(text),
                RenderedReply::Suppressed { .. } => None,
            };
            let (rendered, files) = match rendered {
                Some(text) => {
                    let (text, files) = self.source_files(&text).await?;
                    (Some(text), files)
                }
                None => (None, Vec::new()),
            };
            let goals = match &rendered {
                Some(_) => self.goals_line().await,
                None => None,
            };
            let export = adapter_exports::digest(
                &digest.id.to_string(),
                rendered.as_deref(),
                self.audience,
                self.routine,
                goals.as_deref(),
                self.agent.clone(),
            );
            let output = match &export {
                Some(export) => self.pseudo_timer_output(kind, export)?,
                None => None,
            };
            if !self.queue(output, &files).await? {
                report.fenced = true;
                return Ok(report);
            }
            self.store
                .acknowledge_timer_digest(
                    self.credential,
                    &self.owner,
                    &self.conversation,
                    digest.id,
                )
                .await
                .map_err(|_| SourceError::Source)?;
            report.taken += 1;
        }
        Ok(report)
    }
}
