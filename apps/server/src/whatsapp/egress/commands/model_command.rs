//! `/model` and `/switch`: show the chat's model and change it, with the models
//! and the checks of the chat's settings page.
use super::commands::SWITCH_FOOTER;
use orkestr_v2_contracts::{
    model_denied, CodexModelOption, ConversationProvider, CLAUDE_EFFORTS, CODEX_EFFORTS,
};
use std::fmt::Write as _;

/// What the settings page offers for Claude.
const CLAUDE_MODELS: [&str; 2] = ["opus", "sonnet"];
const CATALOG_MISSING: &str =
    "The list of Codex models can't be read right now. Please try again in a minute.";
/// The reply when Core could not read or change the settings.
pub const MODEL_FAILED: &str =
    "The model could not be read or changed right now. Nothing was changed.";

/// The chat's model now and what it can use.
#[derive(Clone, Debug)]
pub struct Choices {
    pub provider: ConversationProvider,
    /// `None`: the installation's default.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The Codex model a chat without a choice uses.
    pub codex_default: String,
    /// `None`: the catalog can't be read right now.
    pub codex: Option<Vec<CodexModelOption>>,
    /// This installation runs Claude.
    pub claude: bool,
    /// The chat has worked with its provider: the other one needs a hand-over.
    pub provider_fixed: bool,
    /// The chat's settings page.
    pub settings_link: Option<String>,
}

/// The settings a command asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChange {
    pub provider: ConversationProvider,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// One line of the list.
struct Model {
    provider: ConversationProvider,
    id: Option<String>,
    shown: String,
    efforts: Vec<String>,
}

fn provider_name(provider: ConversationProvider) -> &'static str {
    match provider {
        ConversationProvider::Codex => "Codex",
        ConversationProvider::Claude => "Claude",
    }
}

fn model_name(provider: ConversationProvider, model: Option<&str>, codex_default: &str) -> String {
    match (provider, model) {
        (ConversationProvider::Codex, Some(model)) => model.to_owned(),
        (ConversationProvider::Codex, None) => format!("the default model ({codex_default})"),
        (ConversationProvider::Claude, Some(model)) => format!("claude {model}"),
        (ConversationProvider::Claude, None) => "the default Claude model".to_owned(),
    }
}

/// Letters, digits and dots only: "GPT 6.3 astra" is `gpt-6.3-astra`.
fn plain(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '.')
        .collect()
}

fn efforts_of(provider: ConversationProvider) -> Vec<String> {
    provider.efforts().iter().map(|&e| e.to_owned()).collect()
}

impl Choices {
    fn models(&self) -> Vec<Model> {
        let codex = self.codex.iter().flatten().map(|model| Model {
            provider: ConversationProvider::Codex,
            id: Some(model.id.clone()),
            shown: model.id.clone(),
            efforts: model.efforts.clone(),
        });
        let claude = CLAUDE_MODELS.iter().filter(|_| self.claude);
        let claude = claude.map(|model| Model {
            provider: ConversationProvider::Claude,
            id: Some((*model).to_owned()),
            shown: format!("claude {model}"),
            efforts: efforts_of(ConversationProvider::Claude),
        });
        let default = Model {
            provider: self.provider,
            id: None,
            shown: match self.provider {
                ConversationProvider::Codex => format!("default ({})", self.codex_default),
                ConversationProvider::Claude => "default".to_owned(),
            },
            efforts: self.efforts_now(None),
        };
        codex.chain(claude).chain([default]).collect()
    }

    /// The efforts of `model` with the chat's provider.
    fn efforts_now(&self, model: Option<&str>) -> Vec<String> {
        let id = model.unwrap_or(&self.codex_default);
        let codex = self.provider == ConversationProvider::Codex;
        let known = self.codex.iter().flatten().find(|m| codex && m.id == id);
        known.map_or_else(|| efforts_of(self.provider), |m| m.efforts.clone())
    }

    fn now(&self) -> String {
        let model = model_name(self.provider, self.model.as_deref(), &self.codex_default);
        let effort = self.effort.as_deref();
        effort.map_or(model.clone(), |effort| format!("{model}, {effort}"))
    }

    fn hand_over(&self) -> String {
        let link = self.settings_link.as_deref();
        link.map_or("in this chat's settings".to_owned(), |link| {
            format!("in this chat's settings: {link}")
        })
    }

    /// `start`, then `models` with their numbers in the whole list.
    fn list(&self, start: &str, models: &[(usize, &Model)]) -> String {
        let mut text = start.to_owned();
        text.push('\n');
        for (number, model) in models {
            let now = model.provider == self.provider && model.id == self.model;
            let mark = if now { " (now)" } else { "" };
            let _ = write!(text, "\n{number}. {}{mark}", model.shown);
        }
        if self.codex.is_none() {
            let _ = write!(text, "\n\n{CATALOG_MISSING}");
        }
        text.push_str("\n\nWrite /model and the number or the name. An effort can follow.");
        let other = |(_, model): &(usize, &Model)| model.provider != self.provider;
        if self.provider_fixed && models.iter().any(other) {
            let _ = write!(
                text,
                "\nA change between Codex and Claude works only {}",
                self.hand_over()
            );
        }
        text
    }
}

/// What a `/model` or `/switch` of the owner asks for: the settings to save, or
/// the reply.
pub fn plan(text: &str, choices: &Choices) -> Result<ModelChange, String> {
    let mut words: Vec<String> = text
        .split_whitespace()
        .skip(1)
        .map(str::to_lowercase)
        .collect();
    let models = choices.models();
    let all: Vec<(usize, &Model)> = (1..).zip(&models).collect();
    if words.is_empty() {
        let start = format!("This chat uses {}.", choices.now());
        return Err(choices.list(&start, &all));
    }
    let effort = words.pop_if(|word| {
        CODEX_EFFORTS.contains(&word.as_str()) || CLAUDE_EFFORTS.contains(&word.as_str())
    });
    let (provider, model, efforts) = if words.is_empty() {
        let model = choices.model.clone();
        let efforts = choices.efforts_now(model.as_deref());
        (choices.provider, model, efforts)
    } else {
        let model = pick(&words, choices, &all)?;
        (model.provider, model.id.clone(), model.efforts.clone())
    };
    if provider != choices.provider && choices.provider_fixed {
        return Err(format!(
            "This chat works with {}. WhatsApp can't move it to {} yet. You can do that {}",
            provider_name(choices.provider),
            provider_name(provider),
            choices.hand_over()
        ));
    }
    let name = model_name(provider, model.as_deref(), &choices.codex_default);
    let effort = match effort {
        Some(effort) if !efforts.contains(&effort) => {
            return Err(format!(
                "Nothing was changed: {name} has no effort \"{effort}\". It has {}.",
                efforts.join(", ")
            ));
        }
        Some(effort) => Some(effort),
        // As the settings page does: kept where the model has it.
        None => choices.effort.clone().filter(|e| efforts.contains(e)),
    };
    Ok(ModelChange {
        provider,
        model,
        effort,
    })
}

/// The version of a model of the family `name`: 6.3 of `gpt-6.3-astra` for
/// "astra". Compared by its parts, so 6.10 is newer than 6.9.
fn family_version(id: &str, name: &str) -> Option<Vec<u32>> {
    let (version, family) = id.strip_prefix("gpt-")?.split_once('-')?;
    // "codex" names the provider, also if a model ends with it.
    if family != name || name == "codex" {
        return None;
    }
    version.split('.').map(|part| part.parse().ok()).collect()
}

/// The one model that `words` name: its number, its name, its family (the
/// newest one of it) or a part of its name.
fn pick<'a>(
    words: &[String],
    choices: &Choices,
    all: &[(usize, &'a Model)],
) -> Result<&'a Model, String> {
    let said = words.join(" ");
    let shown: String = said.chars().take(60).collect();
    if model_denied(&said) {
        return Err("This model is not allowed here. Nothing was changed.".to_owned());
    }
    if said.bytes().all(|b| b.is_ascii_digit()) {
        // Without the Codex models the numbers would mean something else.
        if choices.codex.is_none() {
            return Err(CATALOG_MISSING.to_owned());
        }
        let found = all.iter().find(|(n, _)| said.parse() == Ok(*n));
        let missing = || choices.list(&format!("There is no number {shown}."), all);
        return found.map(|(_, model)| *model).ok_or_else(missing);
    }
    let said = plain(&said);
    let exact = |model: &Model| {
        plain(model.id.as_deref().unwrap_or("default")) == said || plain(&model.shown) == said
    };
    let part = |model: &Model| {
        let provider = provider_name(model.provider).to_lowercase();
        model.id.is_some() && (plain(&model.shown).contains(&said) || provider == said)
    };
    let newest = || {
        let of_family = all.iter().filter_map(|(number, model)| {
            let version = family_version(model.id.as_deref()?, &said)?;
            Some((version, (*number, *model)))
        });
        of_family
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, model)| model)
    };
    let named = all.iter().find(|(_, model)| exact(model)).copied();
    let found: Vec<_> = match named.or_else(newest) {
        Some(one) => vec![one],
        // Two letters fit by chance.
        None if said.chars().count() < 3 => Vec::new(),
        None => all.iter().copied().filter(|(_, m)| part(m)).collect(),
    };
    match found[..] {
        [(_, model)] => Ok(model),
        [] if choices.codex.is_none() => Err(CATALOG_MISSING.to_owned()),
        [] => Err(choices.list(&format!("No model fits \"{shown}\"."), all)),
        _ => Err(choices.list(&format!("Several models fit \"{shown}\"."), &found)),
    }
}

/// The reply after the change is saved.
pub fn changed(change: &ModelChange, codex_default: &str) -> String {
    let model = model_name(change.provider, change.model.as_deref(), codex_default);
    let effort = match &change.effort {
        Some(effort) => format!(", {effort}"),
        None => " with its default effort".to_owned(),
    };
    format!("This chat now uses {model}{effort}. It counts from your next message.")
}

/// `text` with the footer of the command replies.
pub fn with_footer(text: &str) -> String {
    format!("{text}{SWITCH_FOOTER}")
}

#[cfg(test)]
#[path = "model_command_tests.rs"]
pub(super) mod tests;
