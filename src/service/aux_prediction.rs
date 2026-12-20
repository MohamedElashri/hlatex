const MAX_TITLE_BYTES: usize = 256;

/// Guess the new auxiliary bytes for a single plain-text title edit. The
/// verifier can use the guess only when the clean first pass produces it.
pub(super) fn contents_title(aux: &str, before: &str, after: &str) -> Option<String> {
    let unchanged = before
        .bytes()
        .zip(after.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let (_, prefix) = before.get(..unchanged)?.rsplit_once('{')?;
    let (old_tail, old_suffix) = before.get(unchanged..)?.split_once('}')?;
    let (new_tail, new_suffix) = after.get(unchanged..)?.split_once('}')?;
    if old_suffix != new_suffix {
        return None;
    }
    let old = format!("{prefix}{old_tail}");
    let new = format!("{prefix}{new_tail}");
    let old = old.trim_ascii();
    let new = new.trim_ascii();
    if old == new || !plain_title(old) || !plain_title(new) {
        return None;
    }

    let mut matches = aux.match_indices(old);
    let (offset, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let line_start = aux[..offset].rfind('\n').map_or(0, |end| end + 1);
    let line = aux[line_start..].lines().next()?;
    let (list, contents) = line
        .strip_prefix("\\@writefile{")?
        .split_once("}{\\contentsline ")?;
    if !matches!(list, "toc" | "lof" | "lot") {
        return None;
    }
    let (_, title) = contents.strip_prefix('{')?.split_once("}{")?;
    let title = match title.strip_prefix("\\numberline {") {
        Some(numbered) => numbered.split_once('}')?.1,
        None => title,
    };
    if title.split_once('}')?.0.trim_ascii() != old {
        return None;
    }

    let mut prediction = aux.to_owned();
    prediction.replace_range(offset..offset + old.len(), new);
    Some(prediction)
}

fn plain_title(title: &str) -> bool {
    (1..=MAX_TITLE_BYTES).contains(&title.len())
        && title
            .bytes()
            .all(|byte| (b' '..=b'~').contains(&byte) && !b"{}\\%$&#^_~".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicts_one_plain_title_in_a_contents_record() {
        let aux = "\\relax \n\\@writefile{toc}{\\contentsline {section}{\\numberline {1} Methods}{2}{}\\protected@file@percent }\n";
        assert_eq!(
            contents_title(
                aux,
                "\\section{\nMethods}\nBody",
                "\\section{\nNew methods}\nBody"
            ),
            Some(aux.replace("Methods", "New methods"))
        );
        assert_eq!(
            contents_title(aux, "\\section{Methods}\nBody", "\\section{Methods!}\nBody"),
            Some(aux.replace("Methods", "Methods!"))
        );
        for (before, after) in [
            ("\\section{Methods}", "\\section{Methods \\emph{new}}"),
            ("\\section{Methods}\nold", "\\section{New Methods}\nnew"),
            ("\\label{2}", "\\label{3}"),
        ] {
            assert!(contents_title(aux, before, after).is_none());
        }
        assert!(
            contents_title(
                &aux.repeat(2),
                "\\section{Methods}",
                "\\section{Another title}"
            )
            .is_none()
        );
    }
}
