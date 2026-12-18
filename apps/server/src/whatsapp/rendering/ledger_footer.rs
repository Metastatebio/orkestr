use orkestr_v2_contracts::ledger::whatsapp_goals::WhatsappGoalsFooter;

pub(super) fn goals(summary: &WhatsappGoalsFooter) -> String {
    let mut parts = Vec::new();
    if let Some(main) = &summary.main_goal {
        let title = title(&main.title);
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
    parts.join(" · ").chars().take(180).collect()
}

fn count(number: u64, noun: &str) -> String {
    let plural = if number == 1 { "" } else { "s" };
    format!("{number} {noun}{plural}")
}

fn title(text: &str) -> String {
    let escaped: String = text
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
    match compact.char_indices().nth(55) {
        Some(_) => {
            let prefix: String = compact.chars().take(54).collect();
            format!("{}…", prefix.trim_end())
        }
        None => compact,
    }
}
