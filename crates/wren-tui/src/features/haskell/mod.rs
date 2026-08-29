pub mod entrypoint;

use crate::*;

pub(crate) fn url_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

impl App {
    pub(crate) fn open_hoogle(&mut self) -> Result<()> {
        let query = self.word_under_cursor().unwrap_or_default();
        if query.is_empty() {
            return self.set_message("no Haskell identifier under cursor".to_owned());
        }
        let url = format!("https://hoogle.haskell.org/?hoogle={}", url_encode(&query));
        Command::new("open").arg(&url).spawn().with_context(|| format!("open {url}"))?;
        self.set_message(format!("Hoogle: {query}"))
    }

    pub(crate) fn hoogle_signature(&mut self) -> Result<()> {
        let query = self.word_under_cursor().unwrap_or_default();
        if query.is_empty() {
            return self.set_message("no Haskell identifier under cursor".to_owned());
        }
        if !executable_exists("hoogle") {
            return self.set_message("hoogle is not installed".to_owned());
        }
        let output = Command::new("hoogle").args(["--count=1", "--color=false", "--"]).arg(&query).output().context("run Hoogle")?;
        self.set_message(String::from_utf8_lossy(&output.stdout).lines().next().unwrap_or("no Hoogle result").to_owned())
    }

    pub(crate) fn open_haskell_repl(&mut self, package: bool) -> Result<()> {
        if package && executable_exists("cabal") {
            return self.open_terminal(Some("cabal"), &["repl".into()]);
        }
        let arguments = if package {
            Vec::new()
        } else {
            self.active.document.presentation_path().map(|path| vec![path.to_string_lossy().into_owned().into_boxed_str()]).unwrap_or_default()
        };
        self.open_terminal(Some("ghci"), &arguments)
    }

}
