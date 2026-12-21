//! Parsing of untrusted HTML pages: off the async threads, bounded in time
//! and memory.
//!
//! A page well within the fetch limits can still be hostile. Parse time grows
//! with the square of the nesting depth, and the parser re-creates unclosed
//! formatting tags in every later paragraph, so 3 MiB can become gigabytes.

use std::time::{Duration, Instant};

use html5ever::driver;
use html5ever::tendril::{StrTendril, TendrilSink as _};
use scraper::{Html, HtmlTreeSink};
use tokio::sync::{Mutex, oneshot};

use crate::commands::{TaskGroupError, execution::CommandTaskGroup};

/// Ordinary pages parse in milliseconds.
const PARSE_BUDGET: Duration = Duration::from_secs(2);
/// Nodes plus attributes. Dense ordinary 3 MiB pages stay well below this.
const MAX_ITEMS: usize = 500_000;
/// Both limits are checked between chunks. Small, because every few bytes can
/// re-create thousands of formatting tags.
const CHUNK_BYTES: usize = 64;

/// One page at a time, so hostile links cannot occupy every core.
static PARSE_SLOT: Mutex<()> = Mutex::const_new(());

/// Why a page was not parsed. `Display` is for logs.
#[derive(Debug, thiserror::Error)]
pub enum HtmlError {
    #[error("HTML is too complex to parse")]
    TooComplex,
    #[error("HTML parsing needs an active command task group")]
    NoTaskGroup,
    #[error("could not register the HTML parse")]
    Closed(#[from] TaskGroupError),
    #[error("HTML parse ended without a result")]
    Lost(#[from] oneshot::error::RecvError),
}

/// Parse `html` and run `read` on the document, on a blocking thread owned by
/// the current command's task group.
pub(crate) async fn read_html<R: Send + 'static>(
    html: String,
    read: impl FnOnce(&Html) -> R + Send + 'static,
) -> Result<R, HtmlError> {
    let group = CommandTaskGroup::current().ok_or(HtmlError::NoTaskGroup)?;
    let slot = PARSE_SLOT.lock().await;
    group
        .spawn_blocking(move || {
            // Held by the parse itself: a cancelled command must not free it.
            let _slot = slot;
            parse(&html, PARSE_BUDGET).map(|doc| read(&doc))
        })?
        .await?
}

fn parse(html: &str, budget: Duration) -> Result<Html, HtmlError> {
    let started = Instant::now();
    let sink = HtmlTreeSink::new(Html::new_document());
    let mut parser = driver::parse_document(sink, Default::default());
    let mut rest = html;
    let (mut nodes, mut items) = (0, 0);
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rest.floor_char_boundary(CHUNK_BYTES));
        parser.process(StrTendril::from_slice(chunk));
        {
            let doc = parser.tokenizer.sink.sink.0.borrow();
            let values = doc.tree.values();
            let added = values.len() - nodes;
            nodes += added;
            items += values
                .rev()
                .take(added)
                .map(|node| 1 + node.as_element().map_or(0, |e| e.attrs().count()))
                .sum::<usize>();
        }
        if items > MAX_ITEMS || started.elapsed() > budget {
            return Err(HtmlError::TooComplex);
        }
        rest = tail;
    }
    Ok(parser.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unbounded, this page keeps a core busy for minutes.
    #[test]
    fn deeply_nested_page_stops_at_the_budget() {
        let html = "<article>".repeat(3 * 1024 * 1024 / 9);
        let result = parse(&html, Duration::from_millis(50));
        assert!(matches!(result, Err(HtmlError::TooComplex)));
    }

    #[test]
    fn repeated_formatting_tags_stop_at_the_item_limit() {
        let many_tags: String = (0..1000).map(|i| format!("<b id={i}>")).collect();
        let attrs: String = (0..1000).map(|i| format!("a{i} ")).collect();
        for tags in [many_tags, format!("<b {attrs}>")] {
            let html = format!("<p>{tags}</p>{}", "<p>x</p>".repeat(1000));
            // No time limit: only the item count can stop these.
            let result = parse(&html, Duration::MAX);
            assert!(matches!(result, Err(HtmlError::TooComplex)));
        }
    }

    #[test]
    fn chunked_parse_matches_a_whole_parse() {
        // Odd offset, so chunk ends fall inside characters, tags and entities.
        let html = format!("<p>x{}</p>", "ä&amp;<b>ö</b>".repeat(2000));
        let doc = parse(&html, PARSE_BUDGET).unwrap();
        assert_eq!(doc.html(), Html::parse_document(&html).html());
    }
}
