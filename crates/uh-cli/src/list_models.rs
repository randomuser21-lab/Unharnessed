//! `unharnessed model list [search]`: the models catalog table — registry
//! refresh, the search filter, and the provider/model/context/max-out/
//! thinking/images table.

use crate::mode::RunOptions;

/// Run the model-list runtime path: build the registry against the agent
/// dir, refresh available models, and print the models table. The TS
/// product exits 0 after listing (including the no-models message).
pub fn run(options: &RunOptions) -> Result<i32, String> {
    crate::runtime::block_on(crate::timed::timed_run("list_models", list_inner(options)))
}

async fn list_inner(options: &RunOptions) -> Result<i32, String> {
    let launch = &options.launch;
    let auth = uh_core::auth::AuthStorage::create(&launch.place.agent_dir);
    let mut registry =
        uh_core::models::ModelRegistry::create(auth, launch.place.agent_dir.join("models.toml"));
    if let Some(error) = registry.get_error() {
        crate::stderr_line(&format!("Warning: errors loading models.toml:\n{error}"));
    }
    let models = registry.refresh_available_models().await;
    if models.is_empty() {
        crate::stdout_line(&no_models_available_message());
        return Ok(0);
    }
    let search = options.launch.cli.list_models.clone().flatten();
    let mut filtered = match search {
        Some(pattern) => {
            let matched: Vec<uh_types::ai::Model> = models
                .into_iter()
                .filter(|model| {
                    matches_search(&format!("{} {}", model.provider, model.id), &pattern)
                })
                .collect();
            if matched.is_empty() {
                crate::stdout_line(&format!("No models matching \"{pattern}\""));
                return Ok(0);
            }
            matched
        }
        None => models,
    };
    filtered.sort_by(|a, b| a.provider.cmp(&b.provider).then_with(|| a.id.cmp(&b.id)));
    tracing::debug!(
        target: "harness.cli",
        event = "list_models",
        count = filtered.len(),
    );
    print_table(&filtered);
    Ok(0)
}

/// Whether every space-separated token of `query` matches `text` in order
/// (case-insensitively): the filter `model list <search>` applies to a model's
/// `"<provider> <id>"` text, ported from the TS `tui/src/fuzzy.ts` matcher.
///
/// The port keeps the match rules (an ordered subsequence per token, plus the
/// letters/digits swap, so `m1` finds `1m-model`) and drops the scorer: the
/// table is printed in provider/model order afterwards, so the score the TS
/// matcher also computed was only ever a filter.
fn matches_search(text: &str, query: &str) -> bool {
    let text = text.to_lowercase();
    query.split_whitespace().all(|token| {
        let token = token.to_lowercase();
        in_order(&token, &text)
            || swapped_groups(&token).is_some_and(|swapped| in_order(&swapped, &text))
    })
}

/// Whether `query`'s characters all appear in `text`, in that order.
fn in_order(query: &str, text: &str) -> bool {
    let mut wanted = query.chars().peekable();
    for character in text.chars() {
        if wanted.peek() == Some(&character) {
            wanted.next();
        }
    }
    wanted.peek().is_none()
}

/// The letters-then-digits (or digits-then-letters) twin of `query`, when the
/// query is exactly one of those two groups: the TS matcher retries with the
/// groups swapped, so a "model1" pressed out of order still finds its model.
fn swapped_groups(query: &str) -> Option<String> {
    let letters: String = query.chars().filter(char::is_ascii_lowercase).collect();
    let digits: String = query.chars().filter(char::is_ascii_digit).collect();
    if letters.is_empty() || digits.is_empty() || letters.len() + digits.len() != query.len() {
        return None;
    }
    if query.starts_with(|character: char| character.is_ascii_lowercase()) {
        Some(format!("{digits}{letters}"))
    } else {
        Some(format!("{letters}{digits}"))
    }
}

/// The TS `formatNoModelsAvailableMessage`: guidance toward a
/// models.toml entry (the bundled providers.md/models.md docs it used
/// to point at no longer ship). There is no login surface anymore: the
/// API key lives in that file.
fn no_models_available_message() -> String {
    "No models available. Add a provider with models to models.toml.".to_string()
}

/// One table row's rendered columns.
struct Row {
    provider: String,
    model: String,
    context: String,
    max_out: String,
    thinking: String,
    images: String,
}

impl Row {
    fn from_model(model: &uh_types::ai::Model) -> Self {
        Row {
            provider: model.provider.clone(),
            model: model.id.clone(),
            context: format_token_count(model.context_window),
            max_out: format_token_count(model.max_tokens),
            thinking: yes_no(model.reasoning),
            images: yes_no(
                model
                    .input
                    .iter()
                    .any(|input| matches!(input, uh_types::ai::ModelInput::Image)),
            ),
        }
    }

    fn cells(&self) -> [&str; 6] {
        [
            &self.provider,
            &self.model,
            &self.context,
            &self.max_out,
            &self.thinking,
            &self.images,
        ]
    }
}

fn yes_no(value: bool) -> String {
    (if value { "yes" } else { "no" }).to_string()
}

/// The TS `formatTokenCount`: `1M`/`1.0M`, `128K`/`163.8K`, plain below 1K.
fn format_token_count(count: u64) -> String {
    let count = count as f64;
    if count >= 1_000_000.0 {
        let millions = count / 1_000_000.0;
        if millions.fract() == 0.0 {
            format!("{millions}M")
        } else {
            format!("{millions:.1}M")
        }
    } else if count >= 1_000.0 {
        let thousands = count / 1_000.0;
        if thousands.fract() == 0.0 {
            format!("{thousands}K")
        } else {
            format!("{thousands:.1}K")
        }
    } else {
        format!("{}", count as u64)
    }
}

/// The catalog table: fixed headers, two-space gutters, and every column
/// padded to its widest value (trailing padding included, like the TS
/// `padEnd` render).
fn print_table(models: &[uh_types::ai::Model]) {
    const HEADERS: [&str; 6] = [
        "provider", "model", "context", "max-out", "thinking", "images",
    ];
    let rows: Vec<Row> = models.iter().map(Row::from_model).collect();
    let mut widths = [0usize; 6];
    for (index, header) in HEADERS.iter().enumerate() {
        widths[index] = header.chars().count();
    }
    for row in &rows {
        for (index, cell) in row.cells().iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let line = |cells: [&str; 6]| -> String {
        cells
            .iter()
            .zip(widths)
            .map(|(cell, width)| pad_end(cell, width))
            .collect::<Vec<_>>()
            .join("  ")
    };
    if !crate::stdout_line(&line(HEADERS)) {
        return;
    }
    for row in &rows {
        if !crate::stdout_line(&line(row.cells())) {
            break;
        }
    }
}

/// Pad a cell to `width` characters (never truncates).
fn pad_end(value: &str, width: usize) -> String {
    let len = value.chars().count();
    if len >= width {
        value.to_string()
    } else {
        format!("{value}{}", " ".repeat(width - len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The four fuzzy tests this filter replaced pinned these rules; the
    // filter is a predicate now, so they are asserted directly.
    #[test]
    fn the_search_filter_keeps_its_matching_rules() {
        let model = "Claude 3.5 Sonnet";
        assert!(matches_search(model, "claude"), "case-insensitive");
        assert!(matches_search(model, "sonnet claude"), "tokens, any order");
        assert!(!matches_search(model, "sonnet zzz"), "every token must hit");
        // `model list ""` filters on nothing, so it shows everything.
        assert!(
            matches_search(model, ""),
            "an empty query matches everything"
        );
        // A model pressed out of order: letters and digits swapped.
        assert!(matches_search("model1", "1m"));
        assert!(matches_search("model1", "1model"));
        // The swap covers letters-then-digits and digits-then-letters only:
        // a query mixing the groups is not reordered.
        assert!(!matches_search("gpt-4o", "4ogpt"));
        assert!(matches_search("gpt-4o", "gpt 4o"), "tokens split on space");
        assert!(!matches_search("gpt-4o", "4xg"));
    }

    #[test]
    fn token_count_formats() {
        assert_eq!(format_token_count(100), "100");
        assert_eq!(format_token_count(128_000), "128K");
        assert_eq!(format_token_count(163_840), "163.8K");
        assert_eq!(format_token_count(1_310_720), "1.3M");
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(4_000), "4K");
    }

    #[test]
    fn pad_end_pads_to_width() {
        assert_eq!(pad_end("yes", 6), "yes   ");
        assert_eq!(pad_end("images", 6), "images");
    }
}
