use crate::runner::Anchor;
use crate::snapshot::{Snapshot, portable_relative};

/// Compose a draft from a book root with a dedicated, contiguous chapter list.
/// The full verifier always uses the untouched root.
pub(super) fn draft(snapshot: &Snapshot, anchor: &Anchor) -> Option<Vec<u8>> {
    let path = &anchor.path;
    let root = std::str::from_utf8(snapshot.file(&snapshot.manifest().root)?).ok()?;
    let commands = root.lines().map(command).collect::<Vec<_>>();
    for marker in [
        "\\begin{document}",
        "\\frontmatter",
        "\\mainmatter",
        "\\end{document}",
    ] {
        if commands.iter().filter(|&&line| line == marker).count() != 1 {
            return None;
        }
    }
    let begin = commands
        .iter()
        .position(|&line| line == "\\begin{document}")?;
    let front = commands.iter().position(|&line| line == "\\frontmatter")?;
    let main = commands.iter().position(|&line| line == "\\mainmatter")?;
    let end = commands
        .iter()
        .position(|&line| line == "\\end{document}")?;
    if !(begin < front && front < main && main < end) {
        return None;
    }
    let mut chapters = Vec::new();
    for &line in &commands[main + 1..end] {
        if matches!(line, "\\appendix" | "\\backmatter") {
            break;
        }
        if line.is_empty() {
            continue;
        }
        let input = line.strip_prefix("\\input{")?.strip_suffix('}')?;
        let chapter = if input.ends_with(".tex") {
            input.to_owned()
        } else {
            format!("{input}.tex")
        };
        if !single_chapter(snapshot.file(&chapter)?) || chapters.contains(&chapter) {
            return None;
        }
        chapters.push(chapter);
    }
    let index = chapters.iter().position(|chapter| chapter == path)?;
    if chapters.len() < 2 {
        return None;
    }
    let mut wrapper = root.lines().take(front).collect::<Vec<_>>().join("\n");
    wrapper.push_str(&format!(
        "\n\\mainmatter\n\\setcounter{{chapter}}{{{index}}}\n\\input{{{path}}}\n\\end{{document}}\n"
    ));
    Some(wrapper.into_bytes())
}

pub(super) fn single_chapter(source: &[u8]) -> bool {
    std::str::from_utf8(source).is_ok_and(|text| {
        text.lines()
            .filter(|line| command(line).starts_with("\\chapter{"))
            .take(2)
            .count()
            == 1
    })
}

pub(super) struct TitleDraft {
    pub wrapper: Vec<u8>,
    pub fast_wrapper: Option<Vec<u8>>,
    pub path: String,
    pub prefix_bytes: usize,
}

/// Draft an explicit title page at the beginning of a book.
pub(super) fn title_draft(snapshot: &Snapshot) -> Option<TitleDraft> {
    let root = std::str::from_utf8(snapshot.file(&snapshot.manifest().root)?).ok()?;
    let mut lines = root.lines().enumerate();
    let (begin_at, _) = lines.find(|(_, line)| command(line) == "\\begin{document}")?;
    for (_, line) in lines.by_ref() {
        match command(line) {
            "\\frontmatter" => break,
            "" | "\\frenchspacing" | "\\nonfrenchspacing" => {}
            _ => return None,
        }
    }
    let (cover_at, cover) = lines.find(|(_, line)| !command(line).is_empty())?;
    if !lines.any(|(_, line)| command(line) == "\\mainmatter") {
        return None;
    }
    let input = command(cover).strip_prefix("\\input{")?.strip_suffix('}')?;
    let path = if input.ends_with(".tex") {
        input.to_owned()
    } else {
        format!("{input}.tex")
    };
    if !portable_relative(&path) {
        return None;
    }
    let title = std::str::from_utf8(snapshot.file(&path)?).ok()?;
    let mut body = title.lines().map(command).filter(|line| !line.is_empty());
    if body.next()? != "\\begin{titlepage}" {
        return None;
    }
    body.find(|line| *line == "\\end{titlepage}")?;
    if !body.all(|line| matches!(line, "\\clearpage" | "\\cleardoublepage" | "\\newpage")) {
        return None;
    }
    let mut prefix_bytes = 0;
    for line in title.split_inclusive('\n') {
        prefix_bytes += line.len();
        if command(line) == "\\begin{titlepage}" {
            break;
        }
    }
    let mut wrapper = root.lines().take(cover_at).collect::<Vec<_>>().join("\n");
    let closing = format!("\n\\input{{{path}}}\n\\end{{document}}\n");
    wrapper.push_str(&closing);
    let mut hints = root
        .lines()
        .take(begin_at)
        .filter_map(|line| line.trim().strip_prefix("% hlatex: title-preamble="));
    let fast_wrapper = hints.next().and_then(|preamble| {
        if hints.next().is_some()
            || !portable_relative(preamble)
            || !preamble.ends_with(".tex")
            || !preamble
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
            || preamble == path
            || preamble == snapshot.manifest().root
            || snapshot.file(preamble).is_none()
        {
            return None;
        }
        let body = root
            .lines()
            .skip(begin_at)
            .take(cover_at - begin_at)
            .collect::<Vec<_>>()
            .join("\n");
        Some(format!("\\input{{{preamble}}}\n{body}{closing}").into_bytes())
    });
    Some(TitleDraft {
        wrapper: wrapper.into_bytes(),
        fast_wrapper,
        path,
        prefix_bytes,
    })
}

fn command(line: &str) -> &str {
    line.split('%').next().unwrap_or_default().trim()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::profile::{DEFAULT_PROFILE, Profile};

    use super::*;

    #[test]
    fn title_preamble_is_explicit_and_preserves_the_title_input() {
        let project = tempfile::tempdir().unwrap();
        let entry = project.path().join("main.tex");
        let root = r"\documentclass{book}
\input{ordinary}
\begin{document}
\frenchspacing
\frontmatter
\input{title}
\mainmatter
\end{document}
";
        fs::write(project.path().join("cover-preamble.tex"), "preview only").unwrap();
        fs::write(
            project.path().join("title.tex"),
            "\\begin{titlepage}\nTitle\n\\end{titlepage}\n",
        )
        .unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let capture = |directive: &str| {
            fs::write(&entry, format!("{directive}{root}")).unwrap();
            Snapshot::capture(project.path(), "main.tex", &profile).unwrap()
        };
        let directive = "% hlatex: title-preamble=cover-preamble.tex\n";
        let snapshot = capture(directive);
        let draft = title_draft(&snapshot).unwrap();
        assert_eq!(draft.fast_wrapper.as_deref(), Some(b"\\input{cover-preamble.tex}\n\\begin{document}\n\\frenchspacing\n\\frontmatter\n\\input{title.tex}\n\\end{document}\n".as_slice()));
        assert!(
            String::from_utf8(draft.wrapper)
                .unwrap()
                .contains("\\input{ordinary}")
        );
        assert!(
            snapshot
                .file("main.tex")
                .unwrap()
                .starts_with(directive.as_bytes())
        );
        for invalid in [
            "% hlatex: title-preamble=../cover-preamble.tex\n",
            "% hlatex: title-preamble=title.tex\n",
            "% hlatex: title-preamble=missing.tex\n",
            "% hlatex: title-preamble=cover-preamble.tex\n% hlatex: title-preamble=cover-preamble.tex\n",
        ] {
            assert!(
                title_draft(&capture(invalid))
                    .unwrap()
                    .fast_wrapper
                    .is_none()
            );
        }
    }

    #[test]
    fn drafts_only_chapters_in_the_root_list_and_keeps_source_unchanged() {
        let project = tempfile::tempdir().unwrap();
        let root = r"\documentclass{book}
\begin{document}
\frenchspacing
\frontmatter
\input{intro}
\mainmatter
\input{one}
\input{two.tex}
\appendix
\input{extras}
\end{document}
";
        fs::write(project.path().join("main.tex"), root).unwrap();
        for file in ["one", "two", "extras"] {
            fs::write(
                project.path().join(format!("{file}.tex")),
                format!("\\chapter{{{file}}}\n"),
            )
            .unwrap();
        }
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let snapshot = Snapshot::capture(project.path(), "main.tex", &profile).unwrap();
        let anchor = |path: &str| Anchor {
            path: path.into(),
            line: 1,
            column: 1,
        };
        let wrapper = String::from_utf8(draft(&snapshot, &anchor("two.tex")).unwrap()).unwrap();
        assert!(wrapper.contains("\\frenchspacing\n\\mainmatter\n\\setcounter{chapter}{1}"));
        assert!(wrapper.ends_with("\\input{two.tex}\n\\end{document}\n"));
        assert!(!wrapper.contains("\\input{one}"));
        assert!(draft(&snapshot, &anchor("extras.tex")).is_none());
        assert_eq!(snapshot.file("main.tex"), Some(root.as_bytes()));
        fs::write(
            project.path().join("main.tex"),
            root.replace("\\input{one}", "\\input{one}\n\\newcommand{\\x}{y}"),
        )
        .unwrap();
        let ambiguous = Snapshot::capture(project.path(), "main.tex", &profile).unwrap();
        assert!(draft(&ambiguous, &anchor("two.tex")).is_none());
    }
}
