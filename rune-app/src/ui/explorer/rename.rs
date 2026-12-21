use super::*;

fn proposed(b: &Explorer, index: usize, number: usize) -> Result<PathBuf, String> {
    let entry = b.entry(index);
    let name = if b.selected.len() == 1 {
        b.name.text.clone()
    } else {
        let file = Path::new(entry.name.as_ref());
        let stem = if entry.dir {
            entry.name.as_ref()
        } else {
            file.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&entry.name)
        };
        let mut name = b
            .name
            .text
            .replace("{n}", &format!("{number:02}"))
            .replace("{name}", stem);
        if !entry.dir
            && let Some(extension) = file.extension().and_then(|s| s.to_str())
        {
            name.push('.');
            name.push_str(extension);
        }
        name
    };
    explorer::child(Path::new(b.path()), &name).map_err(|e| e.to_string())
}

fn name_key(path: &Path) -> String {
    let key = path.to_string_lossy();
    if cfg!(any(windows, target_os = "macos")) {
        key.to_lowercase()
    } else {
        key.into_owned()
    }
}

fn plan(b: &Explorer) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if b.name.text.trim().is_empty() {
        return Err("Enter a name or pattern.".into());
    }
    let mut unique = BTreeSet::new();
    let mut pairs = Vec::new();
    for (i, &index) in b.selected.iter().enumerate() {
        let source = PathBuf::from(b.full(index));
        let target = proposed(b, index, i + 1)?;
        if !unique.insert(name_key(&target)) {
            return Err("Two items would have the same name. Include {n} in the pattern.".into());
        }
        if source != target {
            pairs.push((source, target));
        }
    }
    Ok(pairs)
}

pub(super) fn submit(s: &mut AppState) {
    let pairs = match plan(&s.explorer) {
        Ok(v) => v,
        Err(e) => {
            s.explorer.prompt_error = Some(e);
            return;
        }
    };
    let sources: BTreeSet<String> = pairs.iter().map(|(src, _)| name_key(src)).collect();
    for (_, target) in &pairs {
        if !sources.contains(&name_key(target)) && std::fs::symlink_metadata(target).is_ok() {
            s.explorer.prompt_error = Some(format!(
                "{}: The destination name already exists.",
                target.file_name().unwrap_or_default().to_string_lossy()
            ));
            return;
        }
    }
    s.explorer.prompt = None;
    if pairs.is_empty() {
        actions::notice(s, actions::Action::Rename, "Name unchanged", "The selected items already have those names.");
        return;
    }
    transfers::rename(s, pairs);
}

pub(super) fn preview(b: &Explorer, p: Palette) -> El {
    let mut panel = col().px(12.0).py(7.0).w_full().gap(4.0).fill(p.surface_raised)
        .child(text(format!("{} items   ·   {{name}} original name   ·   {{n}} number   ·   File extensions are kept", b.selected.len()))
            .font(fs_medium(12.0)).color(p.text_muted).w_full().wrap());
    for (i, &index) in b.selected.iter().take(3).enumerate() {
        let proposed = proposed(b, index, i + 1);
        let color = if proposed.is_ok() {
            p.accent_text
        } else {
            p.error_fg
        };
        let name = proposed
            .map(|v| {
                v.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|e| e);
        let cell = |s: String| text(s).font(fs(12.5)).grow(1.0).min_w(0.0).truncate();
        panel = panel.child(
            row()
                .w_full()
                .gap(7.0)
                .child(cell(b.entry(index).name.to_string()).color(p.text))
                .child(text("→").font(fs(12.0)).color(p.text_muted))
                .child(cell(name).color(color)),
        );
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bulk_rename_checks_conflicts_before_changing_files() {
        let root = tempfile::tempdir().unwrap();
        let mut s = AppState::default();
        for file in ["a.jpg", "b.jpg", "renamed-02.jpg"] {
            std::fs::write(root.path().join(file), file).unwrap();
        }
        browse_hit(&mut s, root.path().to_str().unwrap(), true);
        s.explorer.selected.extend([0, 1]);
        prompt(&mut s, Prompt::Rename);
        s.explorer.name = TextEdit::new("identical".to_string());
        assert!(plan(&s.explorer).is_err());
        s.explorer.name = TextEdit::new("renamed-{n}".to_string());
        submit(&mut s);
        assert!(root.path().join("a.jpg").exists());
        assert!(root.path().join("b.jpg").exists());
        s.explorer.name = TextEdit::new("photo-{n}".to_string());
        submit(&mut s);
        assert_eq!(
            std::fs::read(root.path().join("photo-02.jpg")).unwrap(),
            b"b.jpg"
        );
        transfers::undo(&mut s);
        transfers::undo(&mut s);
        assert_eq!(std::fs::read(root.path().join("a.jpg")).unwrap(), b"a.jpg");
        assert_eq!(std::fs::read(root.path().join("b.jpg")).unwrap(), b"b.jpg");
    }
}
