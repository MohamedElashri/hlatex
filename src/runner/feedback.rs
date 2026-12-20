use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use crate::model::{BuildError, ErrorCode, IdentityHash, Sha256Digest, Stage};
use crate::snapshot::{EntryContent, Snapshot, SnapshotManifest, portable_relative};

use super::{Access, Dependency, Origin, storage_error, wire};

#[derive(Clone, Default)]
pub(crate) struct Feedback(BTreeMap<String, Vec<u8>>);

pub(super) fn allowed(path: &str) -> bool {
    portable_relative(path)
        && [
            ".aux", ".toc", ".lof", ".lot", ".out", ".bbl", ".bcf", ".run.xml", ".idx", ".ind",
        ]
        .iter()
        .any(|suffix| path.ends_with(suffix))
}

impl Feedback {
    pub(super) fn from_root_aux(stem: &str, data: &[u8]) -> Self {
        Self(BTreeMap::from([(format!("{stem}.aux"), data.to_vec())]))
    }

    pub(crate) fn from_files(
        files: BTreeMap<String, Vec<u8>>,
        manifest: &SnapshotManifest,
    ) -> Result<Self, BuildError> {
        let directories = directories(manifest);
        let mut size = 0;
        for (path, data) in &files {
            size += data.len();
            if size > wire::FEEDBACK_CAP
                || !allowed(path)
                || path
                    .rsplit_once('/')
                    .is_some_and(|(parent, _)| !directories.contains(parent))
            {
                return Err(unsupported(
                    "verified feedback is incompatible with the current source tree",
                ));
            }
        }
        Ok(Self(files))
    }

    pub(super) fn from_tar(data: &[u8], snapshot: &Snapshot) -> Result<Self, BuildError> {
        let directories = directories(snapshot.manifest());
        let mut archive = tar::Archive::new(data);
        let records = archive
            .entries()
            .map_err(|error| unsupported(error.to_string()))?;
        let mut state = Self::default();
        for item in records {
            let mut item = item.map_err(|error| unsupported(error.to_string()))?;
            if !item.header().entry_type().is_file() {
                return Err(unsupported("non-file entry in feedback archive"));
            }
            let raw = item.path_bytes();
            let path = std::str::from_utf8(&raw)
                .map_err(|_| unsupported("invalid UTF-8 feedback path"))?;
            let path = path.strip_prefix("./").unwrap_or(path).to_owned();
            if !allowed(&path)
                || path
                    .rsplit_once('/')
                    .is_some_and(|(parent, _)| !directories.contains(parent))
            {
                return Err(unsupported("invalid or undeclared feedback path").at(&path));
            }
            if item.size() > wire::FEEDBACK_CAP as u64 {
                return Err(unsupported("feedback entry exceeds archive limit"));
            }
            let mut data = Vec::new();
            item.read_to_end(&mut data)
                .map_err(|error| unsupported(error.to_string()))?;
            if state.0.insert(path, data).is_some() {
                return Err(unsupported("duplicate feedback path"));
            }
        }
        Ok(state)
    }

    pub(super) fn materialize(&self, dest: &Path, snapshot: &Snapshot) -> Result<bool, BuildError> {
        let mut directories = snapshot
            .manifest()
            .entries
            .iter()
            .filter(|entry| entry.content == EntryContent::Directory)
            .peekable();
        if self.0.is_empty() && directories.peek().is_none() {
            return Ok(false);
        }
        fs::create_dir(dest).map_err(storage_error)?;
        for entry in directories {
            fs::create_dir(dest.join(&entry.path)).map_err(storage_error)?;
        }
        for (path, data) in &self.0 {
            fs::write(dest.join(path), data).map_err(storage_error)?;
        }
        Ok(true)
    }

    pub(crate) fn files(&self) -> impl ExactSizeIterator<Item = (&str, &[u8])> {
        self.0
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
    }

    pub(crate) fn root_aux_without_helpers(&self, stem: &str) -> Option<&[u8]> {
        let (path, data) = self.0.first_key_value()?;
        (self.0.len() == 1
            && path.strip_suffix(".aux") == Some(stem)
            && !data.split(|&byte| byte == b'\n').any(|line| {
                line.starts_with(b"\\bibdata")
                    || line.starts_with(b"\\bibstyle")
                    || line.starts_with(b"\\@input")
            }))
        .then_some(data.as_slice())
    }

    pub(crate) fn digest(&self, helper: Option<Sha256Digest>) -> Sha256Digest {
        let mut hash = IdentityHash::new(b"hlatex/feedback/v1");
        hash.field(
            helper
                .as_ref()
                .map_or(&[][..], |digest| &digest.bytes()[..]),
        );
        for (path, bytes) in self.files() {
            hash.field(path.as_bytes());
            hash.field(bytes);
        }
        hash.finish()
    }

    pub(crate) fn set_output(&mut self, path: String, bytes: Vec<u8>) {
        self.0.insert(path, bytes);
    }

    pub(crate) fn index_input(&self, stem: &str) -> Self {
        let path = format!("{stem}.idx");
        Self(
            self.0
                .get(&path)
                .map(|data| (path, data.clone()))
                .into_iter()
                .collect(),
        )
    }

    pub(crate) fn retain_index(&mut self, stem: &str, mut generated: Self) {
        let path = format!("{stem}.ind");
        let bytes = generated
            .0
            .remove(&path)
            .expect("successful MakeIndex output");
        self.set_output(path, bytes);
    }

    pub(super) fn check_paths(
        &self,
        dependencies: &[Dependency],
        stem: &str,
        lua_cache: bool,
    ) -> Result<(), BuildError> {
        for dep in dependencies {
            if dep.origin != Origin::Generated {
                if dep.access == Access::Write {
                    return Err(unsupported("TeX wrote outside the output directory").at(&dep.path));
                }
                continue;
            }
            let Some(name) = dep.path.strip_prefix("/out/") else {
                return Err(unsupported("undeclared temporary TeX dependency").at(&dep.path));
            };
            if lua_cache
                && (name.starts_with("luatex-cache/")
                    || (name == "m_t_x_t_e_s_t.tmp" && dep.access == Access::Write))
            {
                continue;
            }
            if allowed(name) {
                if dep.access == Access::Write && !self.0.contains_key(name) {
                    return Err(unsupported("missing generated feedback").at(name));
                }
            } else if dep.access == Access::Read
                || ![
                    ".pdf",
                    ".log",
                    ".fls",
                    ".synctex.gz",
                    ".synctex(busy)",
                    ".synctex.gz(busy)",
                ]
                .iter()
                .any(|ext| name.strip_suffix(ext) == Some(stem))
            {
                return Err(unsupported("undeclared TeX output or feedback").at(name));
            }
        }
        Ok(())
    }

    pub(crate) fn helper_key(
        &self,
        snapshot: &Snapshot,
        stem: &str,
    ) -> Result<Option<Sha256Digest>, BuildError> {
        let mut aux = Aux::default();
        let root = format!("{stem}.aux");
        if !self.0.contains_key(&root) {
            return Ok(None);
        }
        self.walk_aux(&root, &mut aux, 0)?;
        let (databases, style) = match (aux.databases, aux.style) {
            (None, None) => return Ok(None),
            (Some(databases), Some(style)) => (databases, style),
            _ => {
                return Err(unsupported(
                    "BibTeX requires one bibliography database list and one style",
                ));
            }
        };
        let mut hash = IdentityHash::new(b"hlatex/bibtex/v2");
        hash.field(snapshot.manifest().profile_sha256.bytes());
        for (name, data) in aux.files {
            hash.field(name.as_bytes());
            hash_bibtex_aux(&mut hash, data);
        }
        for name in databases.split(',') {
            if !portable_relative(name) {
                return Err(unsupported(
                    "bibliography database must have a relative project path",
                ));
            }
            let path = with_extension(name, ".bib");
            let data = snapshot.file(&path).ok_or_else(|| {
                BuildError::new(
                    Stage::Build,
                    ErrorCode::HelperFailed,
                    "bibliography database is absent from the source snapshot",
                )
                .at(&path)
            })?;
            hash.field(path.as_bytes());
            hash.field(data);
        }
        if !portable_relative(style) || style.contains(',') {
            return Err(unsupported("invalid bibliography style path"));
        }
        let path = with_extension(style, ".bst");
        hash.field(path.as_bytes());
        match snapshot.file(&path) {
            Some(data) => {
                hash.field(b"project");
                hash.field(data);
            }
            None => hash.field(b"pinned-distribution"),
        }
        Ok(Some(hash.finish()))
    }

    pub(crate) fn additional_helpers(
        &self,
        snapshot: &Snapshot,
        stem: &str,
        enabled: bool,
    ) -> Result<[Option<Sha256Digest>; 2], BuildError> {
        let bcf_name = format!("{stem}.bcf");
        let idx_name = format!("{stem}.idx");
        let style_name = format!("{stem}.ist");
        let mut keys = [None, None];
        for path in self.0.keys() {
            for ext in [".bcf", ".idx", ".ind", ".run.xml"] {
                if path.ends_with(ext) && (!enabled || path.strip_suffix(ext) != Some(stem)) {
                    return Err(unsupported(
                        "auxiliary helper output is unsupported by this profile",
                    )
                    .at(path));
                }
            }
        }
        if let Some(bcf) = self.0.get(&bcf_name) {
            let xml = std::str::from_utf8(bcf)
                .map_err(|_| unsupported("Biber control file is not UTF-8"))?;
            let parsed = roxmltree::Document::parse(xml)
                .map_err(|error| unsupported(format!("invalid Biber control file: {error}")))?;
            let root = parsed.root_element();
            if !root.has_tag_name(("https://sourceforge.net/projects/biblatex", "controlfile")) {
                return Err(unsupported("unrecognized Biber control file"));
            }
            let mut hash = IdentityHash::new(b"hlatex/biber/v1");
            hash.field(snapshot.manifest().tree_sha256.bytes());
            hash.field(snapshot.manifest().profile_sha256.bytes());
            hash.field(bcf);
            for element in root
                .descendants()
                .filter(|node| node.has_tag_name("datasource"))
            {
                let name = element.text().unwrap_or_default();
                if element.attribute("type") != Some("file")
                    || element.attribute("datatype") != Some("bibtex")
                    || !portable_relative(name)
                    || !name.ends_with(".bib")
                    || snapshot.file(name).is_none()
                {
                    return Err(
                        unsupported("Biber requires declared project-local .bib inputs").at(name),
                    );
                }
            }
            keys[0] = Some(hash.finish());
        }
        if let Some(idx) = self.0.get(&idx_name) {
            let mut hash = IdentityHash::new(b"hlatex/makeindex/v1");
            hash.field(snapshot.manifest().profile_sha256.bytes());
            hash.field(idx);
            hash.field(snapshot.file(&style_name).unwrap_or_default());
            keys[1] = Some(hash.finish());
        }
        Ok(keys)
    }

    pub(crate) fn helper_output(&self, stem: &str, extension: &str) -> Option<Sha256Digest> {
        self.0
            .get(&format!("{stem}.{extension}"))
            .map(|bytes| Sha256Digest::of(bytes))
    }

    pub(crate) fn repeats_biber_citations(&self, before: &Self, stem: &str) -> bool {
        let path = format!("{stem}.bcf");
        match (before.0.get(&path), self.0.get(&path)) {
            (Some(before), Some(after)) => std::str::from_utf8(before)
                .ok()
                .zip(std::str::from_utf8(after).ok())
                .is_some_and(|(before, after)| duplicate_citation_tail(before, after)),
            _ => false,
        }
    }

    fn walk_aux<'a>(
        &'a self,
        path: &str,
        aux: &mut Aux<'a>,
        depth: usize,
    ) -> Result<(), BuildError> {
        if depth > 64 || !aux.seen.insert(path.to_owned()) {
            return Err(
                unsupported("cyclic, repeated or too deeply nested auxiliary input").at(path),
            );
        }
        let data = self
            .0
            .get(path)
            .ok_or_else(|| unsupported("missing included auxiliary file").at(path))?;
        aux.files.push((path.into(), data));
        for line in data.split(|byte| *byte == b'\n') {
            if let Some(included) = argument(line, b"\\@input")? {
                if !portable_relative(included) || !included.ends_with(".aux") {
                    return Err(unsupported("invalid auxiliary include path").at(path));
                }
                self.walk_aux(included, aux, depth + 1)?;
            }
            if let Some(value) = argument(line, b"\\bibdata")?
                && aux.databases.replace(value).is_some()
            {
                return Err(unsupported("multiple BibTeX database commands").at(path));
            }
            if let Some(value) = argument(line, b"\\bibstyle")?
                && aux.style.replace(value).is_some()
            {
                return Err(unsupported("multiple BibTeX style commands").at(path));
            }
        }
        Ok(())
    }
}

fn hash_bibtex_aux(hash: &mut IdentityHash, data: &[u8]) {
    // BibTeX's get_aux_command_and_process reads these four line commands.
    // Keep long and unusual lines because its line reader can reject them before dispatch.
    let mut commands = IdentityHash::new(b"hlatex/bibtex-aux-commands/v1");
    for line in data.split(|byte| *byte == b'\n') {
        let token = line
            .trim_ascii_start()
            .split(|byte| *byte == b'{')
            .next()
            .unwrap_or_default()
            .trim_ascii_end();
        if matches!(
            token,
            b"\\citation" | b"\\bibdata" | b"\\bibstyle" | b"\\@input"
        ) || line.len() > 1024
            || line
                .iter()
                .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\t' | b'\r'))
        {
            commands.field(line);
        }
    }
    hash.field(commands.finish().bytes());
}

#[derive(Default)]
struct Aux<'a> {
    seen: HashSet<String>,
    files: Vec<(String, &'a [u8])>,
    databases: Option<&'a str>,
    style: Option<&'a str>,
}

fn argument<'a>(line: &'a [u8], command: &[u8]) -> Result<Option<&'a str>, BuildError> {
    let Some(value) = line.strip_prefix(command) else {
        return Ok(None);
    };
    let value = value
        .strip_prefix(b"{")
        .and_then(|bytes| bytes.trim_ascii_end().strip_suffix(b"}"))
        .filter(|value| !value.is_empty() && !value.contains(&b'{') && !value.contains(&b'}'))
        .and_then(|value| std::str::from_utf8(value).ok());
    value
        .map(Some)
        .ok_or_else(|| unsupported("invalid BibTeX auxiliary directive"))
}

fn directories(manifest: &SnapshotManifest) -> HashSet<&str> {
    manifest
        .entries
        .iter()
        .filter(|entry| entry.content == EntryContent::Directory)
        .map(|entry| entry.path.as_str())
        .collect()
}

fn with_extension(name: &str, extension: &str) -> String {
    if name.ends_with(extension) {
        name.into()
    } else {
        format!("{name}{extension}")
    }
}

fn unsupported(message: impl Into<String>) -> BuildError {
    BuildError::new(Stage::Build, ErrorCode::UnsupportedFeedback, message)
}

fn biber_citation_key(line: &str) -> Option<&str> {
    let (_, content) = line.trim().strip_prefix("<bcf:citekey ")?.split_once('>')?;
    content.strip_suffix("</bcf:citekey>")
}

fn duplicate_citation_tail(before: &str, after: &str) -> bool {
    let mut before = before.lines();
    let mut after = after.lines();
    let mut cited = HashSet::new();
    for prior in before.by_ref() {
        let Some(mut line) = after.next() else {
            return false;
        };
        if line != prior {
            if prior.trim() != "</bcf:section>" {
                return false;
            }
            while line != prior {
                if !biber_citation_key(line).is_some_and(|key| cited.contains(key)) {
                    return false;
                }
                let Some(next) = after.next() else {
                    return false;
                };
                line = next;
            }
            return before.eq(after);
        }
        if prior.trim() == "</bcf:section>" {
            cited.clear();
        } else if let Some(key) = biber_citation_key(prior) {
            cited.insert(key);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_feedback_requires_only_the_root_aux_without_helper_commands() {
        let aux = |bytes: &[u8]| Feedback(BTreeMap::from([("main.aux".into(), bytes.to_vec())]));
        let label = br"\newlabel{first}{{1}{1}}";
        assert_eq!(
            aux(label).root_aux_without_helpers("main"),
            Some(&label[..])
        );
        assert!(
            aux(br"\bibdata{refs}")
                .root_aux_without_helpers("main")
                .is_none()
        );
        assert!(
            aux(br"\bibstyle{plain}")
                .root_aux_without_helpers("main")
                .is_none()
        );
        assert!(
            aux(br"\@input{chapter.aux}")
                .root_aux_without_helpers("main")
                .is_none()
        );
        assert!(aux(br"\relax").root_aux_without_helpers("other").is_none());
        let mut indexed = aux(br"\relax");
        indexed.set_output("main.idx".into(), vec![]);
        assert!(indexed.root_aux_without_helpers("main").is_none());
    }

    #[test]
    fn biber_prediction_requires_duplicate_citations_in_the_same_section() {
        let before = r#"<bcf:section>
  <bcf:citekey order="1">alpha</bcf:citekey>
</bcf:section>
<bcf:section>
</bcf:section>
"#;
        let duplicate = "  <bcf:citekey order=\"2\">alpha</bcf:citekey>\n</bcf:section>";
        let repeated = before.replacen("</bcf:section>", duplicate, 1);
        assert!(duplicate_citation_tail(before, &repeated));
        assert!(!duplicate_citation_tail(
            before,
            &repeated.replace("2\">alpha", "2\">beta")
        ));
        assert!(!duplicate_citation_tail(
            before,
            &repeated.replace("1\">alpha", "1\">beta")
        ));
        let other_section = before.replace(
            "<bcf:section>\n</bcf:section>",
            &format!("<bcf:section>\n{duplicate}"),
        );
        assert!(!duplicate_citation_tail(before, &other_section));
        assert!(!duplicate_citation_tail(before, before));
    }

    #[test]
    fn bibtex_identity_ignores_labels_and_keeps_citation_order() {
        let fingerprint = |data: &[u8]| {
            let mut identity = IdentityHash::new(b"bibtex-test");
            hash_bibtex_aux(&mut identity, data);
            identity.finish()
        };
        let prior = br"\citation{a,b}
\newlabel{fig:one}{{1}{1}}
\@input{chapter.aux}
\bibstyle{plain}
\bibdata{refs}";
        let moved = br"\citation{a,b}
\newlabel{fig:one}{{5}{19}}
\@input{chapter.aux}
\bibstyle{plain}
\bibdata{refs}";
        let reordered = br"\citation{b,a}
\newlabel{fig:one}{{1}{1}}
\@input{chapter.aux}
\bibstyle{plain}
\bibdata{refs}";
        assert_eq!(fingerprint(prior), fingerprint(moved));
        assert_ne!(fingerprint(prior), fingerprint(reordered));
    }
}
