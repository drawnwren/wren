use crate::*;

impl App {
    pub(crate) fn open_git(&mut self, words: std::str::SplitWhitespace<'_>) -> Result<()> {
        let arguments = words.map(Box::<str>::from).collect::<Vec<_>>();
        let root = self.active_git_root()?;
        self.open_terminal_in(Some(git_ex_program(&arguments)), &arguments, &root)
    }

    pub(crate) fn active_git_file(&self) -> Result<(PathBuf, PathBuf)> {
        let path = self.active.document.presentation_path().map(Path::to_path_buf).ok_or_else(|| anyhow!("Git action needs a named buffer"))?;
        let root = git_root_for(&path)?;
        let relative = path.strip_prefix(&root).with_context(|| format!("{} is outside {}", path.display(), root.display()))?.to_path_buf();
        Ok((root, relative))
    }

    pub(crate) fn active_git_root(&self) -> Result<PathBuf> {
        match self.active.document.presentation_path() {
            Some(path) => git_root_for(path),
            None => git_root_for(&env::current_dir().context("locate current workspace")?),
        }
    }

    pub(crate) fn active_git_patch(&self) -> Result<(PathBuf, Vec<u8>)> {
        let (root, relative) = self.active_git_file()?;
        if !git_path_tracked(&root, &relative)? {
            let output = Command::new("git")
                .current_dir(&root)
                .args(["add", "--intent-to-add", "--"])
                .arg(&relative)
                .output()
                .context("mark untracked file as intent-to-add")?;
            if !output.status.success() {
                bail!("git add --intent-to-add: {}", String::from_utf8_lossy(&output.stderr).trim());
            }
        }
        let before = git_index_contents(&root, &relative)?;
        let after = self.active.editor.contents();
        let patch = make_git_patch(&root, &relative, &before, &after)?;
        Ok((root, patch))
    }

    pub(crate) fn selected_git_patch(&self) -> Result<(PathBuf, Vec<u8>)> {
        let (root, patch) = self.active_git_patch()?;
        let (cursor_line, _) = self.active.editor.cursor_line_column();
        let line_range = matches!(self.active.editor.mode(), Mode::Visual | Mode::VisualLine).then(|| {
            let region = self.active.editor.selection_byte_range();
            let start = self.active.editor.text().line_of_byte(region.start) + 1;
            let end = self.active.editor.text().line_of_byte(region.end.saturating_sub(1)) + 1;
            start..end.saturating_add(1)
        });
        let selected = select_git_hunk(&patch, cursor_line + 1, line_range.as_ref())?;
        Ok((root, selected))
    }

    pub(crate) fn git_stage_hunk(&mut self) -> Result<()> {
        let (root, patch) = self.selected_git_patch()?;
        git_apply_patch(&root, &patch, true, false)?;
        self.last_staged_patch = Some(patch);
        self.refresh_active_git_baseline();
        self.set_message("staged hunk".to_owned())
    }

    pub(crate) fn git_reset_hunk(&mut self) -> Result<()> {
        let (root, relative) = self.active_git_file()?;
        let before = git_index_contents(&root, &relative)?;
        let after = self.active.editor.contents();
        let cursor = u32::try_from(self.active.editor.cursor_line_column().0).unwrap_or(u32::MAX);
        let hunks = git_hunks(&before, &after);
        let hunk = hunks
            .iter()
            .find(|hunk| {
                let end = hunk.after.end.max(hunk.after.start.saturating_add(1));
                hunk.after.start <= cursor && cursor < end
            })
            .ok_or_else(|| anyhow!("cursor is not in a changed Git hunk"))?;
        let after_range = byte_range_of_lines(&after, hunk.after.start as usize..hunk.after.end as usize);
        let before_range = byte_range_of_lines(&before, hunk.before.start as usize..hunk.before.end as usize);
        let replacement = before.get(before_range).unwrap_or_default().to_owned();
        let transaction = Transaction::new(self.active.editor.revision(), vec![Edit::new(after_range, replacement)])?;
        self.active.editor.apply_transaction(transaction.clone())?;
        self.after_transaction(Some(transaction));
        self.set_message("reset hunk".to_owned())
    }

    pub(crate) fn git_stage_buffer(&mut self) -> Result<()> {
        let (root, patch) = self.active_git_patch()?;
        if patch.is_empty() {
            return self.set_message("buffer has no changes".to_owned());
        }
        git_apply_patch(&root, &patch, true, false)?;
        self.last_staged_patch = Some(patch);
        self.refresh_active_git_baseline();
        self.set_message("staged buffer".to_owned())
    }

    pub(crate) fn git_undo_stage_hunk(&mut self) -> Result<()> {
        let Some(patch) = self.last_staged_patch.take() else {
            return self.set_message("no staged hunk to undo".to_owned());
        };
        let (root, _) = self.active_git_file()?;
        git_apply_patch(&root, &patch, true, true)?;
        self.refresh_active_git_baseline();
        self.set_message("undid staged hunk".to_owned())
    }

    pub(crate) fn git_preview_hunk(&mut self) -> Result<()> {
        let (_, patch) = self.selected_git_patch()?;
        self.popup = Some(TextPopup::new("Git hunk", String::from_utf8_lossy(&patch).into_owned()));
        self.popup_deadline = None;
        self.message.clear();
        Ok(())
    }

    pub(crate) fn git_blame_line(&mut self) -> Result<()> {
        let (root, relative) = self.active_git_file()?;
        let line = self.active.editor.cursor_line_column().0 + 1;
        let output = Command::new("git")
            .current_dir(root)
            .args(["--no-pager", "blame", "--date=short", "-L"])
            .arg(format!("{line},{line}"))
            .arg("--")
            .arg(relative)
            .output()
            .context("run git blame")?;
        if !output.status.success() {
            bail!("git blame: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        self.popup = Some(TextPopup::new("Git blame", String::from_utf8_lossy(&output.stdout).trim()));
        self.popup_deadline = None;
        self.message.clear();
        Ok(())
    }

    pub(crate) fn git_diff_index(&mut self) -> Result<()> {
        let (root, relative) = self.active_git_file()?;
        let root = root.to_string_lossy().into_owned().into_boxed_str();
        let relative = relative.to_string_lossy().into_owned().into_boxed_str();
        self.open_terminal(Some("git"), &["-C".into(), root, "--no-pager".into(), "diff".into(), "--".into(), relative])
    }

    pub(crate) fn move_git_hunk(&mut self, direction: isize) -> Result<()> {
        let current = u32::try_from(self.active.editor.cursor_line_column().0).unwrap_or(u32::MAX);
        let selected = if direction < 0 {
            self.active.git_hunks.iter().rev().find(|hunk| hunk.after.start < current).or_else(|| self.active.git_hunks.last())
        } else {
            self.active.git_hunks.iter().find(|hunk| hunk.after.start > current).or_else(|| self.active.git_hunks.first())
        };
        let Some(hunk) = selected else {
            return self.set_message("no Git hunks".to_owned());
        };
        self.active.editor.set_cursor(self.active.editor.text().byte_of_line(hunk.after.start as usize));
        self.message = format!(
            "hunk -{},{} +{},{}",
            hunk.before.start + 1,
            hunk.before.end.saturating_sub(hunk.before.start),
            hunk.after.start + 1,
            hunk.after.end.saturating_sub(hunk.after.start)
        );
        Ok(())
    }

    pub(crate) fn refresh_active_git_baseline(&mut self) {
        self.active.git_index_text = self.active_git_file().ok().and_then(|(root, relative)| git_index_contents(&root, &relative).ok()).map(Arc::from);
        self.active.refresh_git_hunks();
    }

}
