use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FormatterInvocation {
    pub(crate) program: String,
    pub(crate) arguments: Vec<String>,
}

const FILE_ARGUMENT: &str = "$file";
type JsonFactory = fn() -> serde_json::Value;

pub(crate) struct LanguageToolProfile {
    languages: &'static [&'static str],
    pub(crate) server: Option<LanguageServerProfile>,
    formatter: Option<ToolProfile>,
    diagnostic: Option<ToolProfile>,
}

#[derive(Clone, Copy)]
pub(crate) struct LanguageServerProfile {
    pub(crate) program: &'static str,
    pub(crate) arguments: &'static [&'static str],
    pub(crate) language_id: Option<&'static str>,
    pub(crate) initialization_options: JsonFactory,
    pub(crate) settings: JsonFactory,
}

#[derive(Clone, Copy)]
struct ToolProfile {
    program: &'static str,
    arguments: &'static [&'static str],
    parent_directory: bool,
}

pub(crate) fn language_tool_profile(language: &str) -> Option<&'static LanguageToolProfile> {
    static PROFILES: [LanguageToolProfile; 10] = [
        language_profile(
            &["rust"],
            Some(language_server("rust-analyzer", &[], None, null_json, rust_settings)),
            Some(tool("rustfmt", &["--emit=stdout"], false)),
            Some(tool("cargo", &["clippy", "--quiet", "--message-format=short"], false)),
        ),
        language_profile(
            &["javascript", "typescript", "tsx"],
            Some(language_server("pnpm", &["exec", "typescript-language-server", "--stdio"], None, typescript_initialization_options, typescript_settings)),
            None,
            Some(tool("pnpm", &["exec", "tsc", "--noEmit", "--pretty", "false"], false)),
        ),
        language_profile(
            &["python"],
            Some(language_server("basedpyright-langserver", &["--stdio"], None, null_json, python_settings)),
            Some(tool("ruff", &["format", "--stdin-filename", FILE_ARGUMENT, "-"], false)),
            Some(tool("ruff", &["check", "--output-format=concise", FILE_ARGUMENT], false)),
        ),
        language_profile(
            &["go"],
            Some(language_server("gopls", &[], None, null_json, null_json)),
            Some(tool("gofmt", &[], false)),
            Some(tool("go", &["vet", "./..."], false)),
        ),
        language_profile(
            &["hcl"],
            Some(language_server("terraform-ls", &["serve"], Some("terraform"), null_json, null_json)),
            Some(tool("tofu", &["fmt", "-"], false)),
            Some(tool("tofu", &["validate", "-no-color"], true)),
        ),
        language_profile(
            &["nix"],
            Some(language_server("nixd", &[], None, null_json, nix_settings)),
            Some(tool("nixfmt", &[], false)),
            Some(tool("nix-instantiate", &["--parse", FILE_ARGUMENT], false)),
        ),
        language_profile(
            &["haskell"],
            Some(language_server("haskell-language-server-wrapper", &["--lsp"], None, null_json, haskell_settings)),
            Some(tool("fourmolu", &["--stdin-input-file", FILE_ARGUMENT], false)),
            Some(tool("ghc", &["-fno-code", FILE_ARGUMENT], false)),
        ),
        language_profile(
            &["lua"],
            Some(language_server("lua-language-server", &[], None, null_json, lua_settings)),
            None,
            Some(tool("luac", &["-p", FILE_ARGUMENT], false)),
        ),
        language_profile(
            &["bash"],
            Some(language_server("bash-language-server", &["start"], Some("shellscript"), null_json, null_json)),
            None,
            Some(tool("bash", &["-n", FILE_ARGUMENT], false)),
        ),
        language_profile(
            &["c", "cpp"],
            Some(language_server("clangd", &[], None, null_json, null_json)),
            None,
            Some(tool("clang++", &["-fsyntax-only", FILE_ARGUMENT], false)),
        ),
    ];
    PROFILES.iter().find(|profile| profile.languages.contains(&language))
}

fn null_json() -> serde_json::Value {
    serde_json::Value::Null
}

fn rust_settings() -> serde_json::Value {
    serde_json::json!({"rust-analyzer": {"check": {"command": "clippy"}}})
}

fn typescript_initialization_options() -> serde_json::Value {
    serde_json::json!({"jsx": {"enabled": true}})
}

fn typescript_settings() -> serde_json::Value {
    serde_json::json!({
        "typescript": {
            "suggestionActions": {"enabled": true},
            "updateImportsOnFileMove": {"enabled": "always"}
        },
        "javascript": {"updateImportsOnFileMove": {"enabled": "always"}}
    })
}

fn python_settings() -> serde_json::Value {
    serde_json::json!({
        "python": {"pythonPath": null},
        "basedpyright": {"analysis": {
            "autoSearchPaths": true,
            "useLibraryCodeForTypes": true,
            "diagnosticMode": "workspace",
            "inlayHints": {
                "variableTypes": true,
                "callArgumentNames": true,
                "functionReturnTypes": true,
                "parameterNames": true
            }
        }}
    })
}

fn nix_settings() -> serde_json::Value {
    serde_json::json!({"nixd": {"nixpkgs": {"expr": null}, "formatting": {"command": ["nixfmt"]}}})
}

fn haskell_settings() -> serde_json::Value {
    serde_json::json!({"haskell": {
        "plugin": {
            "hlint": {"diagnosticsOn": true, "codeActionsOn": true},
            "fourmolu": {"config": {"external": true}}
        },
        "formattingProvider": "fourmolu"
    }})
}

fn lua_settings() -> serde_json::Value {
    serde_json::json!({"Lua": {"runtime": {"version": "LuaJIT"}, "workspace": {"checkThirdParty": false}}})
}

const fn language_profile(
    languages: &'static [&'static str],
    server: Option<LanguageServerProfile>,
    formatter: Option<ToolProfile>,
    diagnostic: Option<ToolProfile>,
) -> LanguageToolProfile {
    LanguageToolProfile { languages, server, formatter, diagnostic }
}

const fn language_server(
    program: &'static str,
    arguments: &'static [&'static str],
    language_id: Option<&'static str>,
    initialization_options: JsonFactory,
    settings: JsonFactory,
) -> LanguageServerProfile {
    LanguageServerProfile { program, arguments, language_id, initialization_options, settings }
}

const fn tool(program: &'static str, arguments: &'static [&'static str], parent_directory: bool) -> ToolProfile {
    ToolProfile { program, arguments, parent_directory }
}

impl ToolProfile {
    fn arguments(&self, path: &Path) -> Vec<String> {
        let file = path.to_string_lossy();
        self.arguments.iter().map(|argument| if *argument == FILE_ARGUMENT { file.as_ref() } else { *argument }).map(str::to_owned).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndentStyle {
    pub(crate) expand_tabs: bool,
    pub(crate) width: usize,
}

pub(crate) fn detect_indent_style(text: &str) -> IndentStyle {
    let mut tab_lines = 0;
    let mut widths = Vec::new();
    for line in text.lines().take(2_000) {
        if line.starts_with('\t') {
            tab_lines += 1;
            continue;
        }
        let width = line.bytes().take_while(|byte| *byte == b' ').count();
        if width > 0 && !line.trim().is_empty() {
            widths.push(width);
        }
    }
    if tab_lines > widths.len() {
        return IndentStyle { expand_tabs: false, width: 2 };
    }
    let width = widths.into_iter().filter(|width| *width <= 8).reduce(greatest_common_divisor).filter(|width| *width > 1).unwrap_or(2).clamp(2, 8);
    IndentStyle { expand_tabs: true, width }
}

pub(crate) fn greatest_common_divisor(mut left: usize, mut right: usize) -> usize {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

pub(crate) fn wrap_editor_text(source: &str, width: usize) -> String {
    let first = source.lines().next().unwrap_or_default();
    let indentation = &first[..first.len().saturating_sub(first.trim_start().len())];
    let trimmed = first.trim_start();
    let marker = ["// ", "# ", "-- ", "* "].into_iter().find(|marker| trimmed.starts_with(marker)).unwrap_or("");
    let prefix = format!("{indentation}{marker}");
    let words = source
        .lines()
        .flat_map(|line| {
            let line = line.trim_start();
            line.strip_prefix(marker).unwrap_or(line).split_whitespace()
        })
        .collect::<Vec<_>>();
    if words.is_empty() {
        return source.to_owned();
    }
    let mut output = prefix.clone();
    let mut column = prefix.chars().count();
    for word in words {
        let separator = usize::from(column > prefix.chars().count());
        if column + separator + word.chars().count() > width && column > prefix.chars().count() {
            output.push('\n');
            output.push_str(&prefix);
            output.push_str(word);
            column = prefix.chars().count() + word.chars().count();
        } else {
            if separator == 1 {
                output.push(' ');
                column += 1;
            }
            output.push_str(word);
            column += word.chars().count();
        }
    }
    if source.ends_with('\n') {
        output.push('\n');
    }
    output
}

pub(crate) fn formatter_invocation(path: &Path) -> Option<FormatterInvocation> {
    let language = bundled_language_id(path)?;
    if matches!(language, "c" | "cpp") {
        let mut arguments = vec!["--mode=c".to_owned(), "--suffix=none".to_owned()];
        if let Some(options) = find_upward(path, ".astylerc") {
            arguments.push(format!("--options={}", options.display()));
        }
        return Some(FormatterInvocation { program: "astyle".to_owned(), arguments });
    }
    let profile = language_tool_profile(language)?.formatter.as_ref()?;
    Some(FormatterInvocation { program: profile.program.to_string(), arguments: profile.arguments(path) })
}

pub(crate) fn find_upward(path: &Path, name: &str) -> Option<PathBuf> {
    let mut directory = path.parent();
    while let Some(current) = directory {
        let candidate = current.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        directory = current.parent();
    }
    None
}

pub(crate) fn executable_exists(program: &str) -> bool {
    if program.contains(std::path::MAIN_SEPARATOR) {
        return Path::new(program).is_file();
    }
    env::var_os("PATH").is_some_and(|path| env::split_paths(&path).any(|directory| directory.join(program).is_file()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticInvocation {
    pub(crate) program: String,
    pub(crate) arguments: Vec<String>,
    pub(crate) directory: PathBuf,
}

pub(crate) fn diagnostic_invocation(path: &Path, workspace_root: &Path) -> Option<DiagnosticInvocation> {
    let language = bundled_language_id(path)?;
    let profile = language_tool_profile(language)?.diagnostic.as_ref()?;
    let directory = profile.parent_directory.then(|| path.parent()).flatten().unwrap_or(workspace_root).to_path_buf();
    Some(DiagnosticInvocation { program: profile.program.to_string(), arguments: profile.arguments(path), directory })
}

pub(crate) fn parse_diagnostic_line(line: &str, directory: &Path) -> Option<QuickfixEntry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let mut parts = line.splitn(4, ':');
    let raw_path = parts.next()?.trim();
    let line_number = parts.next()?.trim().parse::<usize>().ok()?;
    let column = parts.next().and_then(|value| value.trim().parse::<usize>().ok()).unwrap_or(1);
    let message = parts.next().unwrap_or_default().trim();
    let path = PathBuf::from(raw_path);
    let path = if path.is_absolute() { path } else { directory.join(path) };
    let lowercase = message.to_ascii_lowercase();
    let severity = [(Severity::Error, &["error"][..]), (Severity::Warning, &["warning", "warn"][..]), (Severity::Hint, &["hint"][..])]
        .into_iter()
        .find(|(_, markers)| markers.iter().any(|marker| lowercase.contains(marker)))
        .map_or(Severity::Info, |(severity, _)| severity);
    Some(QuickfixEntry::diagnostic(path, line_number.max(1), column.max(1), severity, message))
}
