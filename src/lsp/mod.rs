pub mod client;
pub mod framing;
pub mod position;
pub mod store;

use std::path::{Path, PathBuf};
use std::str::FromStr as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspLanguage {
    Rust,
    Python,
    TypeScript,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

pub fn language_for_path(path: &Path) -> Option<LspLanguage> {
    match extension(path) {
        "rs" => Some(LspLanguage::Rust),
        "py" | "pyi" => Some(LspLanguage::Python),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => {
            Some(LspLanguage::TypeScript)
        }
        _ => None,
    }
}

pub fn language_id(path: &Path) -> &'static str {
    match extension(path) {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        _ => "typescript",
    }
}

pub fn find_server(
    language: LspLanguage,
    which: impl Fn(&str) -> Option<PathBuf>,
) -> Option<ServerCommand> {
    let candidates: &[(&str, &[&str])] = match language {
        LspLanguage::Rust => &[("rust-analyzer", &[])],
        LspLanguage::TypeScript => &[("typescript-language-server", &["--stdio"])],
        LspLanguage::Python => &[
            ("basedpyright-langserver", &["--stdio"]),
            ("pyright-langserver", &["--stdio"]),
            ("pylsp", &[]),
        ],
    };
    candidates.iter().find_map(|(name, args)| {
        which(name).map(|program| ServerCommand {
            program,
            args: args.iter().map(|arg| arg.to_string()).collect(),
        })
    })
}

pub fn path_to_uri(path: &Path) -> lsp_types::Uri {
    let url = url::Url::from_file_path(path).expect("an absolute path");
    lsp_types::Uri::from_str(url.as_str()).expect("a file URL is a valid URI")
}

pub fn uri_to_path(uri: &lsp_types::Uri) -> Option<PathBuf> {
    url::Url::parse(uri.as_str()).ok()?.to_file_path().ok()
}

fn extension(path: &Path) -> &str {
    path.extension().and_then(|ext| ext.to_str()).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn which_of(available: &'static [&'static str]) -> impl Fn(&str) -> Option<PathBuf> {
        move |name| {
            available
                .contains(&name)
                .then(|| PathBuf::from("/usr/local/bin").join(name))
        }
    }

    #[test]
    fn paths_map_to_their_language() {
        let cases = [
            ("main.rs", Some(LspLanguage::Rust)),
            ("app.py", Some(LspLanguage::Python)),
            ("types.pyi", Some(LspLanguage::Python)),
            ("index.ts", Some(LspLanguage::TypeScript)),
            ("view.tsx", Some(LspLanguage::TypeScript)),
            ("script.js", Some(LspLanguage::TypeScript)),
            ("view.jsx", Some(LspLanguage::TypeScript)),
            ("README.md", None),
        ];

        for (path, language) in cases {
            assert_eq!(language_for_path(Path::new(path)), language, "{path}");
        }
    }

    #[test]
    fn paths_map_to_their_language_id() {
        let cases = [
            ("main.rs", "rust"),
            ("app.py", "python"),
            ("index.ts", "typescript"),
            ("view.tsx", "typescriptreact"),
            ("script.js", "javascript"),
            ("view.jsx", "javascriptreact"),
        ];

        for (path, id) in cases {
            assert_eq!(language_id(Path::new(path)), id, "{path}");
        }
    }

    #[test]
    fn rust_uses_rust_analyzer() {
        let server = find_server(LspLanguage::Rust, which_of(&["rust-analyzer"])).unwrap();

        assert_eq!(
            server.program,
            PathBuf::from("/usr/local/bin/rust-analyzer")
        );
        assert!(server.args.is_empty());
    }

    #[test]
    fn typescript_uses_typescript_language_server_over_stdio() {
        let server = find_server(
            LspLanguage::TypeScript,
            which_of(&["typescript-language-server"]),
        )
        .unwrap();

        assert_eq!(
            server.program,
            PathBuf::from("/usr/local/bin/typescript-language-server")
        );
        assert_eq!(server.args, vec!["--stdio".to_string()]);
    }

    #[test]
    fn python_prefers_basedpyright() {
        let which = which_of(&["pylsp", "pyright-langserver", "basedpyright-langserver"]);

        let server = find_server(LspLanguage::Python, which).unwrap();

        assert_eq!(
            server.program,
            PathBuf::from("/usr/local/bin/basedpyright-langserver")
        );
        assert_eq!(server.args, vec!["--stdio".to_string()]);
    }

    #[test]
    fn python_falls_back_to_pyright_then_pylsp() {
        let pyright = find_server(
            LspLanguage::Python,
            which_of(&["pylsp", "pyright-langserver"]),
        )
        .unwrap();
        let pylsp = find_server(LspLanguage::Python, which_of(&["pylsp"])).unwrap();

        assert_eq!(
            pyright.program,
            PathBuf::from("/usr/local/bin/pyright-langserver")
        );
        assert_eq!(pylsp.program, PathBuf::from("/usr/local/bin/pylsp"));
        assert!(pylsp.args.is_empty());
    }

    #[test]
    fn a_missing_server_gives_none() {
        assert_eq!(find_server(LspLanguage::Rust, which_of(&[])), None);
    }

    #[test]
    fn a_path_with_a_space_round_trips_through_a_uri() {
        let path = Path::new("/tmp/my project/src/main.rs");

        let uri = path_to_uri(path);

        assert_eq!(uri.as_str(), "file:///tmp/my%20project/src/main.rs");
        assert_eq!(uri_to_path(&uri), Some(path.to_path_buf()));
    }
}
