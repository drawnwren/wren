#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Host framework for Wren.
//!
//! Wren assumes many contributors arrive with a narrow prompt, a few nearby
//! files, and no complete model of the editor. The locally obvious change
//! should be the globally correct change.
//!
//! This crate is the package-level analog of that host: it never imports
//! application code (`wren-tui`). Application features plug into reserved
//! files that the TUI discovers at build time.

pub use wren_types::CommandClass;

/// Inputs the host is designed around. A coding agent usually optimizes for
/// what fits in its immediate context.
pub const AGENT_BEHAVIORS: &[&str] = &[
    "Copy the nearest working pattern.",
    "Edit the file already open.",
    "Choose the shortest path that compiles.",
    "Avoid deleting code whose callers are not visible.",
    "Follow the requested implementation even when it conflicts with a system invariant.",
];

/// Five rules the host and application layout enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchitectureRule {
    ConventionalPathRequiresFewerDecisions,
    ForbiddenDependenciesFailMechanically,
    DurableValuesHaveOneWriter,
    ProductWorkAddsIsolatedFiles,
    ExceptionsAreNarrowAndReviewed,
}

impl ArchitectureRule {
    #[must_use]
    pub const fn all() -> [Self; 5] {
        [
            Self::ConventionalPathRequiresFewerDecisions,
            Self::ForbiddenDependenciesFailMechanically,
            Self::DurableValuesHaveOneWriter,
            Self::ProductWorkAddsIsolatedFiles,
            Self::ExceptionsAreNarrowAndReviewed,
        ]
    }

    #[must_use]
    pub const fn statement(self) -> &'static str {
        match self {
            Self::ConventionalPathRequiresFewerDecisions => "The conventional path requires fewer decisions than a shortcut.",
            Self::ForbiddenDependenciesFailMechanically => "Forbidden dependencies fail mechanically.",
            Self::DurableValuesHaveOneWriter => "Every durable value has one obvious writer.",
            Self::ProductWorkAddsIsolatedFiles => "New product work adds isolated files rather than branches in shared roots.",
            Self::ExceptionsAreNarrowAndReviewed => "Exceptions are narrow, explicit, and reviewed as architecture changes.",
        }
    }
}

/// Public nouns that carry the rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicNoun {
    Feature,
    Entrypoint,
    Client,
    Host,
    PackageBoundary,
}

/// Static description of one leader/palette command. Bindings live in the
/// application feature that owns the entrypoint; the host crate only names
/// the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDecl {
    pub sequence: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub class: CommandClass,
}

/// Custom Ex surface contributed by a feature. Names are matched before the
/// closed Ex v1 parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExDecl {
    pub names: &'static [&'static str],
}

/// Which-key group contributed with a feature's leader sequences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeymapGroup {
    pub prefix: &'static str,
    pub description: &'static str,
}

/// Reserved feature manifest discovered from `entrypoint.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entrypoint {
    pub name: &'static str,
    pub commands: &'static [CommandDecl],
    pub ex_commands: &'static [ExDecl],
    pub keymap_groups: &'static [KeymapGroup],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryError {
    pub message: Box<str>,
}

/// Mechanical uniqueness checks for discovered entrypoints.
pub fn validate_inventory(entrypoints: &[Entrypoint]) -> Result<(), InventoryError> {
    let mut features = Vec::new();
    let mut command_names = Vec::new();
    let mut sequences = Vec::new();
    let mut ex_names = Vec::new();
    for entrypoint in entrypoints {
        if features.contains(&entrypoint.name) {
            return Err(InventoryError { message: format!("duplicate feature {}", entrypoint.name).into() });
        }
        features.push(entrypoint.name);
        for command in entrypoint.commands {
            if command_names.contains(&command.name) {
                return Err(InventoryError { message: format!("duplicate command {}", command.name).into() });
            }
            if sequences.contains(&command.sequence) {
                return Err(InventoryError { message: format!("duplicate leader sequence {:?}", command.sequence).into() });
            }
            command_names.push(command.name);
            sequences.push(command.sequence);
        }
        for ex in entrypoint.ex_commands {
            for name in ex.names {
                if ex_names.contains(name) {
                    return Err(InventoryError { message: format!("duplicate Ex command {name}").into() });
                }
                ex_names.push(name);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_rules_are_public_and_stable() {
        assert_eq!(ArchitectureRule::all().len(), 5);
        assert!(ArchitectureRule::ProductWorkAddsIsolatedFiles.statement().contains("isolated files"));
    }

    #[test]
    fn inventory_rejects_duplicate_command_names() {
        const LEFT: Entrypoint = Entrypoint {
            name: "left",
            commands: &[CommandDecl { sequence: "a", name: "shared.command", description: "left", class: CommandClass::Realtime }],
            ex_commands: &[],
            keymap_groups: &[],
        };
        const RIGHT: Entrypoint = Entrypoint {
            name: "right",
            commands: &[CommandDecl { sequence: "b", name: "shared.command", description: "right", class: CommandClass::Realtime }],
            ex_commands: &[],
            keymap_groups: &[],
        };
        assert!(validate_inventory(&[LEFT, RIGHT]).is_err());
    }
}
