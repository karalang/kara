//! B-2026-12-03-79: an index whose `[` is closed by the wrong bracket, or
//! never closed, made the parser spin, and the server stopped answering
//! the outline and formatting requests for that document.

use kara_lsp::analysis;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn outline_and_formatting_return_on_a_misclosed_index() {
    for src in [
        "v[)",
        "1[}",
        "s[{",
        "s[[",
        "fn main() { let a = v[1); }\nfn b() {}\n",
    ] {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let syms = analysis::document_symbols(src);
            let formatted = analysis::formatting(src);
            let _ = tx.send((syms.len(), formatted.is_none()));
        });
        let (_, unformatted) = rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("{src:?}: the outline or formatting did not return"));
        assert!(
            unformatted,
            "{src:?}: a source that does not parse was formatted"
        );
    }
}
