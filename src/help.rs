//! `/commands`: docs/COMMANDS.md, sent as direct messages.
//!
//! Discord renders headings, bold and code in messages but not tables, so each
//! table row becomes a list line, and the text is split into messages under
//! Discord's 2000-character limit, between sections where it can be.

const COMMANDS: &str = include_str!("../docs/COMMANDS.md");
/// Discord's limit is 2000; the margin keeps a split line safely under it.
const PAGE_LIMIT: usize = 1900;

/// The command list as messages, in order.
pub fn pages() -> Vec<String> {
    paginate(&to_discord(COMMANDS))
}

/// Turn the Markdown tables into list lines; everything else Discord shows as
/// it is.
fn to_discord(markdown: &str) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let line = line.trim_end();
        if !line.starts_with('|') {
            out.push(line.to_owned());
            continue;
        }
        let is_header = lines
            .get(index + 1)
            .is_some_and(|next| next.starts_with("|---") || next.starts_with("| ---"));
        if is_header || line.starts_with("|---") || line.starts_with("| ---") {
            continue;
        }
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        out.push(match cells.as_slice() {
            [name, text] => format!("- {name} · {text}"),
            [name, "", text] => format!("- {name} · {text}"),
            [name, also, text] => format!("- {name} (also {also}) · {text}"),
            _ => format!("- {}", cells.join(" · ")),
        });
    }
    // A table followed its intro line directly; keep one blank line between.
    out.join("\n").replace("\n\n\n", "\n\n")
}

/// Pack whole sections into messages, splitting a section by lines only when
/// it is too long for one message on its own.
fn paginate(text: &str) -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') || sections.is_empty() {
            sections.push(String::new());
        }
        let section = sections.last_mut().expect("a section was just pushed");
        section.push_str(line);
        section.push('\n');
    }

    let mut pages: Vec<String> = Vec::new();
    let mut page = String::new();
    for section in sections {
        if page.len() + section.len() > PAGE_LIMIT && !page.trim().is_empty() {
            pages.push(std::mem::take(&mut page));
        }
        if section.len() <= PAGE_LIMIT {
            page.push_str(&section);
            continue;
        }
        for line in section.lines() {
            if page.len() + line.len() + 1 > PAGE_LIMIT && !page.trim().is_empty() {
                pages.push(std::mem::take(&mut page));
            }
            page.push_str(line);
            page.push('\n');
        }
    }
    if !page.trim().is_empty() {
        pages.push(page);
    }
    pages
        .into_iter()
        .map(|page| page.trim().to_owned())
        .filter(|page| !page.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{PAGE_LIMIT, pages, to_discord};

    #[test]
    fn every_page_fits_in_a_message() {
        let pages = pages();
        assert!(pages.len() > 1);
        for page in &pages {
            assert!(
                page.chars().count() <= 2000,
                "{} chars",
                page.chars().count()
            );
            assert!(page.len() <= PAGE_LIMIT + 1);
        }
    }

    #[test]
    fn tables_become_list_lines() {
        let text = pages().join("\n");
        assert!(!text.lines().any(|line| line.starts_with('|')));
        assert!(text.contains("- `/play source:` · Queues"));
        assert!(text.contains("- `skip` (also `next`, `s`) · Skips"));
        assert!(text.contains("- `stop` · Stops"));
        assert!(text.contains("/commands"));
    }

    /// `cargo test print_pages -- --ignored --nocapture` shows the messages.
    #[test]
    #[ignore]
    fn print_pages() {
        for (index, page) in pages().iter().enumerate() {
            println!(
                "===== {} ({} chars)\n{page}",
                index + 1,
                page.chars().count()
            );
        }
    }

    #[test]
    fn a_header_row_is_dropped() {
        let text = to_discord("Intro\n\n| A | B |\n|---|---|\n| x | y |\n");
        assert_eq!(text, "Intro\n\n- x · y");
    }
}
