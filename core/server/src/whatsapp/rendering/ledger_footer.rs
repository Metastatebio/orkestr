pub(super) mod local_paths;

use orkestr_v2_contracts::ledger::{whatsapp_goals::WhatsappGoalsFooter, WhatsappLedgerItem};
use orkestr_v2_store_sqlite::ledger::WhatsappLedgerFooter;

pub(super) fn append(
    text: &mut String,
    ledger: Option<&WhatsappLedgerFooter>,
    goals: Option<&WhatsappGoalsFooter>,
    routine: bool,
    shared: bool,
) -> Vec<WhatsappLedgerItem> {
    let mut items = Vec::new();
    if let Some(ledger) = ledger {
        if routine {
            if let Some(work) = ledger
                .work
                .as_deref()
                .and_then(|work| local_paths::rewrite(work, shared))
            {
                super::append(text, &work);
            }
        }
        if let Some(questions) =
            local_paths::rewrite(&ledger.text, shared).filter(|text| !text.is_empty())
        {
            super::append(text, &questions);
            items.clone_from(&ledger.items);
        }
    }
    if let Some(goals) = goals.filter(|_| routine) {
        if let Some(line) = self::goals(goals, shared) {
            super::append(text, &line);
        }
    }
    items
}

fn goals(summary: &WhatsappGoalsFooter, shared: bool) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(main) = &summary.main_goal {
        let title = title(&main.title, shared)?;
        if !title.is_empty() {
            parts.push(format!("Goal {}: {title}", main.n));
        }
    }
    if summary.extra_goals > 0 {
        parts.push(format!("+{}", count(summary.extra_goals as u64, "goal")));
    }
    let mut open = Vec::new();
    if summary.open_tasks > 0 {
        open.push(count(summary.open_tasks, "task"));
    }
    if summary.open_decisions > 0 {
        open.push(count(summary.open_decisions as u64, "decision"));
    }
    if !open.is_empty() {
        parts.push(format!("Open: {}", open.join(" · ")));
    }
    Some(parts.join(" · ").chars().take(180).collect())
}

fn count(number: u64, noun: &str) -> String {
    let plural = if number == 1 { "" } else { "s" };
    format!("{number} {noun}{plural}")
}

fn title(text: &str, shared: bool) -> Option<String> {
    let text = text.replace('`', "｀").replace('~', "～");
    let rewritten = local_paths::rewrite(&text, shared)?;
    let escaped: String = rewritten
        .chars()
        .filter(|ch| !ch.is_control() || ch.is_whitespace())
        .map(|ch| match ch {
            '*' => '＊',
            '_' => '＿',
            '~' => '～',
            '`' => '｀',
            '[' => '［',
            ']' => '］',
            '>' => '＞',
            '@' => '＠',
            ch => ch,
        })
        .collect();
    let compact = escaped.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(match compact.char_indices().nth(55) {
        Some(_) => {
            let prefix: String = compact.chars().take(54).collect();
            format!("{}…", prefix.trim_end())
        }
        None => compact,
    })
}
