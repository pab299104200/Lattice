//! The optional semantic-search step of `lattice install`.
//!
//! Semantic search needs two downloads: the pinned embedding model and the
//! ONNX Runtime library. `install` checks for both. When either is missing it
//! describes the feature and asks; `--with-embeddings` installs without
//! asking, `--no-embeddings` skips the question, and a non-interactive install
//! never blocks: it prints how to enable the feature later.

use anyhow::Result;
use lattice_core::embeddings::{
    install_shared_embedding_model, install_shared_onnx_runtime, onnx_runtime_available,
    platform_onnx_runtime_asset, verified_shared_embedding_model_path, EmbeddingModelInstallStatus,
    OnnxRuntimeInstallStatus, ONNX_RUNTIME_VERSION,
};
use std::io::{BufRead, IsTerminal, Write};

/// What the operator asked for on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SemanticChoice {
    /// Ask when something is missing (the default).
    Ask,
    /// `--with-embeddings`
    Install,
    /// `--no-embeddings`
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SemanticStatus {
    pub model: bool,
    pub runtime: bool,
    /// A pinned ONNX Runtime build exists for this OS and architecture.
    pub runtime_installable: bool,
}

impl SemanticStatus {
    fn ready(&self) -> bool {
        self.model && self.runtime
    }
}

pub(crate) trait SemanticSetup {
    fn status(&self) -> SemanticStatus;
    fn interactive(&self) -> bool;
    /// Show `description` and ask; `true` means yes.
    fn ask(&self, description: &str) -> Result<bool>;
    /// Install whatever is missing; returns one line per component.
    fn install(&self) -> Result<String>;
}

pub(crate) const ENABLE_LATER: &str = "Enable it later with `lattice install --with-embeddings`.";

/// The feature, its measured effect, and its costs, shown before asking.
pub(crate) fn feature_description(status: &SemanticStatus) -> String {
    let mut missing = Vec::new();
    if !status.runtime {
        missing.push(format!(
            "ONNX Runtime {ONNX_RUNTIME_VERSION} (about 15-20 MB, Microsoft's official build from PyPI)"
        ));
    }
    if !status.model {
        missing.push(
            "the all-MiniLM-L6-v2 embedding model (about 87 MB, from Hugging Face)".to_string(),
        );
    }
    let downloads = missing
        .iter()
        .map(|item| format!("  - {item}"))
        .collect::<Vec<_>>()
        .join("\n");
    [
        "Semantic search (optional)",
        "",
        "Lattice can also rank code by meaning, using a small embedding model that runs",
        "locally; no code leaves this machine. It finds code when a request's words",
        "differ from the code's, such as \"security monitoring feed\" for siem.py.",
        "On Lattice's benchmark of 128 change requests across three repositories it",
        "raised the share with the right file in the top 5 answers from 80% to 88%.",
        "",
        "Downloads (checksum-verified, installed once per user under ~/.lattice):",
        &downloads,
        "",
        "Cost: the first index of each repository embeds every symbol in the background",
        "(about 1 minute for 200 files, about 9 minutes for 1,500 files); queries are",
        "answered meanwhile. Later restarts re-embed only changed files. The vectors take",
        "about 100 MB for a 1,500-file repository. Turn it off at any time with",
        "LATTICE_ENABLE_BACKGROUND_VECTOR_SYNC=0.",
    ]
    .join("\n")
}

/// Decide, ask if needed, and install. Returns the line(s) to add to the
/// install report.
pub(crate) fn semantic_search_step(
    choice: SemanticChoice,
    setup: &dyn SemanticSetup,
) -> Result<String> {
    let status = setup.status();
    if choice == SemanticChoice::Skip {
        return Ok(if status.ready() {
            "Semantic search: enabled (embedding model and ONNX Runtime are installed).".to_string()
        } else {
            format!("Semantic search: not enabled (--no-embeddings). {ENABLE_LATER}")
        });
    }
    if status.ready() && choice == SemanticChoice::Ask {
        return Ok(
            "Semantic search: enabled (embedding model and ONNX Runtime are installed)."
                .to_string(),
        );
    }
    if !status.runtime && !status.runtime_installable {
        return Ok(format!(
            "Semantic search: not available automatically on {}-{}. Install ONNX Runtime {ONNX_RUNTIME_VERSION}, set ORT_DYLIB_PATH to the library, then run `lattice install --with-embeddings`.",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }
    let install = match choice {
        SemanticChoice::Install => true,
        SemanticChoice::Skip => false,
        SemanticChoice::Ask if setup.interactive() => setup.ask(&feature_description(&status))?,
        SemanticChoice::Ask => {
            return Ok(format!(
                "Semantic search: not enabled. It ranks code by meaning with a local embedding model (+8 points of right-file-in-top-5 on Lattice's benchmark; downloads about 100 MB). {ENABLE_LATER}"
            ))
        }
    };
    if !install {
        return Ok(format!("Semantic search: left off. {ENABLE_LATER}"));
    }
    let installed = setup.install()?;
    Ok(format!(
        "{installed}\nSemantic search: enabled. Restart the Lattice daemon so it loads the model; each repository is embedded in the background on its next load."
    ))
}

/// The real machine: files on disk, the terminal, and network installs.
pub(crate) struct SystemSemanticSetup;

impl SemanticSetup for SystemSemanticSetup {
    fn status(&self) -> SemanticStatus {
        SemanticStatus {
            model: verified_shared_embedding_model_path().is_some(),
            runtime: onnx_runtime_available(),
            runtime_installable: platform_onnx_runtime_asset().is_some(),
        }
    }

    fn interactive(&self) -> bool {
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    }

    fn ask(&self, description: &str) -> Result<bool> {
        let mut out = std::io::stdout();
        writeln!(out, "\n{description}\n")?;
        write!(out, "Enable semantic search now? [y/N] ")?;
        out.flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        Ok(parse_yes(&answer))
    }

    fn install(&self) -> Result<String> {
        let mut lines = Vec::new();
        if !onnx_runtime_available() {
            lines.push(match install_shared_onnx_runtime()? {
                OnnxRuntimeInstallStatus::Installed(path) => {
                    format!(
                        "installed checksum-verified ONNX Runtime at {}",
                        path.display()
                    )
                }
                OnnxRuntimeInstallStatus::AlreadyInstalled(path) => {
                    format!("ONNX Runtime is already installed at {}", path.display())
                }
            });
        } else {
            lines.push("ONNX Runtime is already available".to_string());
        }
        lines.push(match install_shared_embedding_model()? {
            EmbeddingModelInstallStatus::Installed(path) => format!(
                "installed checksum-verified shared embedding model at {}",
                path.display()
            ),
            EmbeddingModelInstallStatus::AlreadyInstalled(path) => format!(
                "shared checksum-verified embedding model is already installed at {}",
                path.display()
            ),
        });
        Ok(lines.join("\n"))
    }
}

fn parse_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct Fake {
        status: SemanticStatus,
        interactive: bool,
        answer: bool,
        asked: RefCell<Option<String>>,
        installs: Cell<usize>,
    }
    impl Fake {
        fn new(model: bool, runtime: bool, interactive: bool, answer: bool) -> Self {
            Self {
                status: SemanticStatus {
                    model,
                    runtime,
                    runtime_installable: true,
                },
                interactive,
                answer,
                asked: RefCell::new(None),
                installs: Cell::new(0),
            }
        }
    }
    impl SemanticSetup for Fake {
        fn status(&self) -> SemanticStatus {
            self.status
        }
        fn interactive(&self) -> bool {
            self.interactive
        }
        fn ask(&self, description: &str) -> Result<bool> {
            *self.asked.borrow_mut() = Some(description.to_string());
            Ok(self.answer)
        }
        fn install(&self) -> Result<String> {
            self.installs.set(self.installs.get() + 1);
            Ok("installed".to_string())
        }
    }

    #[test]
    fn a_missing_runtime_is_described_and_asked_about_and_yes_installs() {
        let fake = Fake::new(true, false, true, true);
        let report = semantic_search_step(SemanticChoice::Ask, &fake).unwrap();
        let asked = fake.asked.borrow().clone().expect("asked");
        assert!(asked.contains("Semantic search (optional)"), "{asked}");
        assert!(
            asked.contains("ONNX Runtime 1.23.2"),
            "lists what is missing: {asked}"
        );
        assert!(
            !asked.contains("all-MiniLM"),
            "the model is installed: {asked}"
        );
        assert!(asked.contains("no code leaves this machine"), "{asked}");
        assert!(
            asked.contains("(optional)\n\nLattice"),
            "paragraphs are separated: {asked}"
        );
        assert_eq!(fake.installs.get(), 1);
        assert!(report.contains("Semantic search: enabled"), "{report}");
    }

    #[test]
    fn no_leaves_it_off_and_says_how_to_enable_later() {
        let fake = Fake::new(false, false, true, false);
        let report = semantic_search_step(SemanticChoice::Ask, &fake).unwrap();
        assert!(fake.asked.borrow().is_some());
        assert_eq!(fake.installs.get(), 0);
        assert!(
            report.contains("left off") && report.contains("--with-embeddings"),
            "{report}"
        );
    }

    #[test]
    fn a_non_interactive_install_never_blocks_or_downloads() {
        let fake = Fake::new(false, false, false, true);
        let report = semantic_search_step(SemanticChoice::Ask, &fake).unwrap();
        assert!(fake.asked.borrow().is_none());
        assert_eq!(fake.installs.get(), 0);
        assert!(report.contains("--with-embeddings"), "{report}");
    }

    #[test]
    fn flags_override_the_question_and_installed_setups_are_not_asked() {
        let fake = Fake::new(false, false, true, false);
        semantic_search_step(SemanticChoice::Install, &fake).unwrap();
        assert!(fake.asked.borrow().is_none());
        assert_eq!(fake.installs.get(), 1);

        let fake = Fake::new(false, false, true, true);
        let report = semantic_search_step(SemanticChoice::Skip, &fake).unwrap();
        assert!(fake.asked.borrow().is_none());
        assert_eq!(fake.installs.get(), 0);
        assert!(report.contains("--no-embeddings"), "{report}");

        let fake = Fake::new(true, true, true, false);
        let report = semantic_search_step(SemanticChoice::Ask, &fake).unwrap();
        assert!(fake.asked.borrow().is_none());
        assert!(report.contains("enabled"), "{report}");
    }

    #[test]
    fn an_unsupported_platform_gets_manual_steps_instead_of_a_download() {
        let mut fake = Fake::new(true, false, true, true);
        fake.status.runtime_installable = false;
        let report = semantic_search_step(SemanticChoice::Ask, &fake).unwrap();
        assert!(fake.asked.borrow().is_none());
        assert_eq!(fake.installs.get(), 0);
        assert!(report.contains("ORT_DYLIB_PATH"), "{report}");
    }

    #[test]
    fn only_y_or_yes_means_yes() {
        for yes in ["y", "Y", "yes", " YES\n"] {
            assert!(parse_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "sure", "yep"] {
            assert!(!parse_yes(no), "{no:?}");
        }
    }
}
