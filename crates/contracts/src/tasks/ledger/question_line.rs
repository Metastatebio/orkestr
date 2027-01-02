//! Where an accepted reply asks a recorded question: its exact `R-n question`
//! line, anywhere in the reply, but not in code or in quoted text.

/// Whether `text` has the line `reference question` in plain text. The line
/// starts at the margin and may be bold as a whole; only its spacing is free.
pub fn asks_question(text: &str, reference: &str, question: &str) -> bool {
    let mut markup = Markup::default();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if is_question(line, reference, question) && markup.plain(line, lines.clone()) {
            return true;
        }
        // Text pasted with written-out line breaks can hide markup in a line.
        for part in line.replace("\\r", "").split("\\n") {
            markup.read(part);
        }
    }
    false
}

fn is_question(line: &str, reference: &str, question: &str) -> bool {
    let line = line.trim_end();
    let bold = |mark: &str| line.strip_prefix(mark)?.strip_suffix(mark);
    let line = bold("**").or_else(|| bold("*")).unwrap_or(line);
    !line.contains("\\n")
        && !line.contains("\\r")
        && line.split_once(' ').is_some_and(|(label, words)| {
            label == reference && words.split_whitespace().eq(question.split_whitespace())
        })
}

/// The markup that is open after the lines read so far.
#[derive(Default)]
struct Markup {
    /// Mark, length and indentation of an open code block.
    fence: Option<(char, usize, usize)>,
    /// A `[Replying to …` block, until `"]` or a lone `]` ends it.
    bracket: bool,
    /// A `>` quote; its paragraph goes on until an empty line.
    quote: bool,
    /// Length of the backticks that may have opened code in this paragraph.
    ticks: Option<usize>,
}

impl Markup {
    fn plain<'a>(&self, line: &'a str, rest: impl Iterator<Item = &'a str>) -> bool {
        // Backticks open code only if the same paragraph closes them. Three
        // or more also go over empty lines, as WhatsApp shows them.
        let code = self.ticks.is_some_and(|open| {
            std::iter::once(line)
                .chain(rest)
                .take_while(|line| {
                    open >= 3 || !line.trim().is_empty() && fence(line.trim_start()).is_none()
                })
                .flat_map(ticks)
                .any(|run| run == open)
        });
        self.fence.is_none() && !self.bracket && !self.quote && !code
    }

    fn read(&mut self, line: &str) {
        let body = line.trim_start();
        let indent = line.len() - body.len();
        if let Some((mark, length, margin)) = self.fence {
            let run = body.len() - body.trim_start_matches(mark).len();
            if run >= length && indent <= margin + 3 && body[run..].trim().is_empty() {
                self.fence = None;
            }
            return;
        }
        let fence = fence(body);
        if body.is_empty() || fence.is_some() {
            self.quote = false;
            self.ticks = self.ticks.filter(|open| *open >= 3 && fence.is_none());
            self.fence = fence.map(|(mark, length)| (mark, length, indent));
            return;
        }
        if self.bracket {
            let end = body.trim_end();
            self.bracket = !(end == "]" || end.ends_with("\"]"));
            return;
        }
        self.quote |= item(body).starts_with('>');
        self.bracket = body.starts_with("[Replying to ")
            && !(body.trim_end().ends_with(']')
                && body.matches('[').count() == body.matches(']').count());
        for run in ticks(line) {
            self.ticks = match self.ticks {
                Some(open) if open == run => None,
                Some(open) => Some(open),
                None => Some(run),
            };
        }
    }
}

/// The line without its list marks.
fn item(mut body: &str) -> &str {
    while let Some(rest) = body
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .strip_prefix(['-', '*', '+', '.', ')'])
        .filter(|rest| rest.starts_with(' '))
    {
        body = rest.trim_start();
    }
    body
}

/// The code block a line opens, also as a list item.
fn fence(body: &str) -> Option<(char, usize)> {
    let body = item(body);
    ['`', '~'].into_iter().find_map(|mark| {
        let info = body.trim_start_matches(mark);
        let length = body.len() - info.len();
        (length >= 3 && !(mark == '`' && info.contains('`'))).then_some((mark, length))
    })
}

fn ticks(line: &str) -> impl Iterator<Item = usize> + '_ {
    line.split(|c| c != '`')
        .map(str::len)
        .filter(|length| *length > 0)
}

#[cfg(test)]
mod tests {
    use super::asks_question;

    #[test]
    fn an_exact_line_counts_anywhere_outside_code_and_quotes() {
        let line = "R-2 Which color?";
        for text in [
            line.into(),
            format!("The draft is ready.\n\n{line}\n\nMore context"),
            format!("Task T-3 registered: Prepare a sample.\nR-1 Which size?\n{line}"),
            format!("R-1 Which size?\n\n{line}"),
            format!("Done:\n- sample\n{line}\n"),
            format!("**{line}**"),
            format!("Intro\n*{line}*"),
            "Intro\nR-2  Which   color? ".into(),
            format!("> An older answer\n\n{line}"),
            format!("```text\nsample\n```\n{line}"),
            format!("- ~~~\n  sample\n  ~~~\n{line}"),
            format!("[Replying to an earlier message\nsome text\n]\n{line}"),
            format!("It isn`t final yet.\n{line}"),
            format!("Use `sample.txt` here.\n{line}"),
            format!("See [the list] first.\n{line}"),
            format!("[Anna and\nBen] are ready.\n{line}"),
            format!("[Replying to Anna: \"yes\"]\n{line}"),
            format!("[Replying to Anna: \"See [1]\nand more\"]\n{line}"),
            format!("Use ```sample``` here.\n\n{line}"),
        ] {
            assert!(asks_question(&text, "R-2", "Which color?"), "{text}");
        }
        for text in [
            format!("> {line}"),
            format!("> An older answer\n{line}"),
            format!("- > An older answer\n{line}"),
            format!("1. - > An older answer\n{line}"),
            format!("    {line}"),
            format!("- {line}"),
            format!("`{line}`"),
            format!("A `long\n{line}\nsample` here"),
            format!("```text\n{line}\n```"),
            format!("````text\n```\n{line}\n````"),
            format!("```text\n```example\n{line}\n```"),
            format!("1. ~~~\n{line}\n~~~"),
            format!("```\nunfinished\n{line}"),
            format!("[Replying to an earlier message\n{line}\n]"),
            format!("[Replying to [Anna]\n{line}\n]"),
            format!("[Replying to Anna: \"See [1]\n[2]\n{line}\"]"),
            format!("[Replying to Anna: \"See [1]\n[2]\n{line}\nmore\"]"),
            format!("Look ```code\n\n{line}\n\nend```"),
            format!("Intro\\n```text\\ninside\\nmore\n{line}\n\\nfooter\\n```"),
            format!("Intro\\n{line}"),
            format!("Earlier I asked {line}"),
            "R-2 Which color? Or none?".into(),
            "R-22 Which color?".into(),
            "R-2: Which color?".into(),
        ] {
            assert!(!asks_question(&text, "R-2", "Which color?"), "{text}");
        }
    }
}
