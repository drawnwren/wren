use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub fn git_root_for(path: &Path) -> Result<PathBuf> {
    let directory = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
    let output = Command::new("git").current_dir(directory).args(["rev-parse", "--show-toplevel"]).output().context("locate Git root")?;
    if !output.status.success() {
        bail!("not inside a Git repository");
    }
    let root = String::from_utf8(output.stdout).context("Git root is not UTF-8")?;
    Ok(PathBuf::from(root.trim()))
}

pub fn git_branch_for(path: &Path) -> Option<String> {
    let root = git_root_for(path).ok()?;
    let output = Command::new("git").current_dir(root).args(["symbolic-ref", "--quiet", "--short", "HEAD"]).output().ok()?;
    if !output.status.success() {
        return Some("HEAD".to_owned());
    }
    let branch = String::from_utf8(output.stdout).ok()?;
    Some(branch.trim().to_owned())
}
