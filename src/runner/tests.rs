use std::env;
use std::path::PathBuf;
use std::thread;

use super::*;
use crate::profile::DEFAULT_PROFILE;

fn native(profile: &Profile) -> Runner {
    let path = |name| PathBuf::from(env::var_os(name).expect("native gVisor test input required"));
    Runner::prepare(
        profile,
        &path("HLATEX_TEST_RUNTIME_ARCHIVE"),
        &path("HLATEX_TEST_RUNSC"),
        &Cancellation::default(),
    )
    .expect("prepare the locked runtime")
}

fn fixture(source: &Path, profile: &Profile, text: &str) -> Snapshot {
    fs::write(source.join("main.tex"), text).unwrap();
    Snapshot::capture(source, "main.tex", profile).unwrap()
}

#[test]
#[ignore = "requires the locked academic XeLaTeX runtime and rootless gVisor"]
fn native_xelatex_first_page_matches_the_complete_pdf() {
    let profile = Profile::resolve("tl-xe-academic-1").unwrap();
    let runner = native(&profile);
    let project = tempfile::tempdir().unwrap();
    let snapshot = fixture(
        project.path(),
        &profile,
        r"\documentclass{article}
\usepackage{fontspec}
\setmainfont{TeX Gyre Pagella}
\begin{document}
The first page contains text and \(x^2\).
\newpage
The second page is part of the complete document.
\end{document}
",
    );
    let token = Cancellation::default();
    let opening_token = Cancellation::default();
    let (draft, opening_pass) = runner
        .initial_preview_image(&snapshot, &opening_token)
        .unwrap();
    let draft = match draft {
        preview::PreviewImage::Png(png) => png,
        preview::PreviewImage::Rgb {
            pixels,
            width,
            height,
        } => preview::encode_rgb_image(width, height, &pixels).unwrap(),
        #[cfg(feature = "texyon-preview")]
        preview::PreviewImage::Rgba { .. } => panic!("expected a XeLaTeX raster"),
    };
    let complete = runner
        .run_pass(&snapshot, Budget::Verification, &token)
        .unwrap();
    assert_eq!(complete.pages.len(), 2);
    let pdf = complete
        .artifacts
        .iter()
        .find(|artifact| artifact.name == "pdf")
        .unwrap();
    let first = runner
        .raster_page_number(
            pdf.bytes(),
            1,
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap()
        .png;
    assert!(
        draft == first,
        "first-page pixels differ from the complete XeLaTeX PDF"
    );
    let mut resident = runner.raster_worker(pdf.bytes()).unwrap();
    assert!(
        resident
            .page(3, Instant::now() + Duration::from_secs(8), &token)
            .unwrap()
            .is_none()
    );
    for (page, expected) in [(2, None), (1, Some(first))] {
        let deadline = Instant::now() + Duration::from_secs(8);
        let expected = expected.unwrap_or_else(|| {
            runner
                .raster_page_number(pdf.bytes(), page, deadline, &token)
                .unwrap()
                .png
        });
        let actual = resident.page(page, deadline, &token).unwrap().unwrap();
        assert_eq!(actual.physical_page, page);
        assert!(
            actual.png == expected,
            "resident page {page} differs from a standalone render"
        );
    }
    drop(resident);

    let focus = Anchor {
        path: "main.tex".into(),
        line: 7,
        column: 1,
    };
    let anchor = sync_anchor(&snapshot, Some(&focus)).unwrap();
    let mut provisional = None;
    let mut clean_draft = None;
    let verified = crate::build::converge_observed(
        &runner,
        &snapshot,
        &token,
        crate::build::BuildPreview {
            first: Some((&anchor, Some(&focus))),
            verified: Some((&anchor, Some(&focus))),
            ..Default::default()
        },
        |pdf, map, page| {
            clean_draft = Some((pdf.sha256, map.sha256));
            provisional = page;
        },
    )
    .unwrap();
    let provisional = provisional.expect("the first verification pass includes a raster");
    assert_eq!(provisional.physical_page, 2);
    let final_page = runner
        .raster_page_number(
            verified.pdf.bytes(),
            2,
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap();
    assert!(provisional.png == final_page.png);
    let inspected = verified
        .verified_page
        .expect("the matching provisional raster is available after inspection");
    assert_eq!(inspected.physical_page, 2);
    assert!(inspected.png == final_page.png);
    let staged = runner.stage_source(&snapshot, &token).unwrap();
    for mode in [
        PredictedRaster::PageIndex,
        PredictedRaster::FirstPage,
        PredictedRaster::Full,
    ] {
        let started = Instant::now();
        let pass = runner
            .tex_staged(
                &staged,
                Some(&verified.feedback),
                LIMITS.verification,
                started + Duration::from_secs(8),
                &token,
                Some(TexRender::Inspect(&anchor, mode)),
            )
            .unwrap();
        assert_eq!(pass.artifacts[0].sha256, verified.pdf.sha256);
        assert_eq!(pass.artifacts[3].sha256, verified.synctex.sha256);
        let dimensions = |pages: &[Page]| {
            pages
                .iter()
                .map(|page| (page.number, page.width_pt, page.height_pt))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            dimensions(pass.pages.as_deref().unwrap()),
            dimensions(&verified.manifest.pages)
        );
        if mode == PredictedRaster::PageIndex {
            assert_eq!(pass.mapped_page, Some(2));
            assert!(pass.rendered_page(Some(&focus), started).is_none());
        } else {
            let page = pass.rendered_page(Some(&focus), started).unwrap();
            assert_eq!(page.physical_page, 2);
            assert!(page.png == final_page.png);
        }
    }
    let stale = Feedback::from_files(
        std::collections::BTreeMap::from([(
            "main.aux".into(),
            br"\errmessage{Obsolete prediction}".to_vec(),
        )]),
        snapshot.manifest(),
    )
    .unwrap();
    for (seed, first_raster, raster) in [
        (verified.feedback.clone(), false, PredictedRaster::FirstPage),
        (stale.clone(), false, PredictedRaster::FirstPage),
        (verified.feedback.clone(), true, PredictedRaster::FirstPage),
        (stale.clone(), true, PredictedRaster::FirstPage),
        (verified.feedback.clone(), false, PredictedRaster::Bounded),
        (stale.clone(), false, PredictedRaster::Bounded),
        (verified.feedback.clone(), true, PredictedRaster::Bounded),
        (stale, true, PredictedRaster::Bounded),
    ] {
        let workers = Arc::new(tokio::sync::Semaphore::new(1));
        let inspection = Arc::new(tokio::sync::Semaphore::new(1));
        let defer_draft = first_raster;
        let rejected = seed.digest(None) != verified.feedback.digest(None);
        let mut fallback = None;
        let result = crate::build::converge_observed(
            &runner,
            &snapshot,
            &Cancellation::default(),
            crate::build::BuildPreview {
                first: first_raster.then_some((&anchor, Some(&focus))),
                verified: Some((&anchor, Some(&focus))),
                second: Some(crate::build::PredictedPass {
                    seed,
                    permit: workers.clone().try_acquire_owned().unwrap(),
                    raster,
                }),
                inspection_slot: Some(&inspection),
                prefer_verified_raster: defer_draft,
                ..Default::default()
            },
            |pdf, map, page| {
                if defer_draft {
                    assert!(page.is_none());
                    fallback = Some((pdf.sha256, map.sha256));
                }
            },
        )
        .unwrap();
        if defer_draft && rejected {
            assert_eq!(fallback, clean_draft);
        }
        assert_eq!(result.pdf.sha256, verified.pdf.sha256);
        assert_eq!(result.synctex.sha256, verified.synctex.sha256);
        assert_eq!(result.manifest.passes.len(), verified.manifest.passes.len());
        assert_eq!(workers.available_permits(), 1);
        assert_eq!(inspection.available_permits(), 1);
        assert!(
            result
                .verified_page
                .is_some_and(|page| page.png == final_page.png)
        );
    }
    let workers = Arc::new(tokio::sync::Semaphore::new(1));
    let inspection = Arc::new(tokio::sync::Semaphore::new(1));
    let cancelled = Cancellation::default();
    let failure = crate::build::converge_observed(
        &runner,
        &snapshot,
        &cancelled,
        crate::build::BuildPreview {
            verified: Some((&anchor, Some(&focus))),
            second: Some(crate::build::PredictedPass {
                seed: verified.feedback.clone(),
                permit: workers.clone().try_acquire_owned().unwrap(),
                raster: PredictedRaster::Bounded,
            }),
            inspection_slot: Some(&inspection),
            ..Default::default()
        },
        |_, _, _| cancelled.cancel(),
    )
    .err()
    .unwrap();
    assert_eq!(failure.code, ErrorCode::Cancelled);
    assert_eq!(workers.available_permits(), 1);
    assert_eq!(inspection.available_permits(), 1);
    for (stream_focus, reuse_page) in [
        (true, Some(0)),
        (true, Some(1)),
        (true, Some(2)),
        (true, None),
        (false, None),
    ] {
        use std::io::Write;

        let (reader, writer) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let inspection = thread::scope(|scope| {
            scope.spawn(|| {
                let mut stream = fs::File::from(writer);
                writeln!(stream, "{}", verified.pdf.size).unwrap();
                stream.write_all(verified.pdf.bytes()).unwrap();
                if let Some(reuse_page) = reuse_page {
                    writeln!(stream, "{reuse_page}").unwrap();
                    stream.write_all(verified.synctex.bytes()).unwrap();
                }
            });
            runner.inspect_waiting_for_artifacts(
                reader,
                stream_focus.then_some((anchor.as_str(), &focus)),
                Instant::now() + Duration::from_secs(8),
                &token,
            )
        })
        .unwrap();
        assert_eq!(inspection.pages.len(), 2);
        match reuse_page {
            Some(2) => {
                assert_eq!(inspection.matched_page, Some(2));
                assert!(inspection.raster.is_none());
            }
            Some(_) => {
                assert_eq!(inspection.matched_page, None);
                assert!(
                    inspection
                        .raster
                        .is_some_and(|page| page.physical_page == 2 && page.png == final_page.png)
                );
            }
            None => {
                assert_eq!(inspection.matched_page, None);
                assert!(inspection.raster.is_none());
            }
        }
    }
    let continued_token = Cancellation::default();
    let continued = crate::build::converge_observed(
        &runner,
        &snapshot,
        &continued_token,
        crate::build::BuildPreview {
            first: Some(("", None)),
            verified: Some(("", None)),
            opening: Some(opening_pass.expect("the first pass fits the opening budget")),
            ..Default::default()
        },
        |_, _, _| {},
    )
    .unwrap();
    assert_eq!(continued.pdf.sha256, verified.pdf.sha256);
    assert_eq!(continued.synctex.sha256, verified.synctex.sha256);
    assert_eq!(
        continued.manifest.passes.len(),
        verified.manifest.passes.len()
    );
    assert_eq!(
        continued.manifest.passes[0].feedback_sha256,
        verified.manifest.passes[0].feedback_sha256
    );
    assert!(
        continued
            .verified_page
            .is_some_and(|page| page.physical_page == 1 && page.png == draft)
    );
    let missing = Anchor {
        path: "missing.tex".into(),
        line: 1,
        column: 1,
    };
    let unmapped = runner
        .inspect_with_preview(
            verified.pdf.bytes(),
            Some((
                verified.synctex.bytes(),
                "1:1:./missing.tex",
                Some(&missing),
            )),
            Some(2),
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap();
    assert_eq!(unmapped.pages.len(), 2);
    assert!(unmapped.raster.is_none());
    assert!(unmapped.matched_page.is_none());
    let first_page = runner
        .inspect_with_preview(
            verified.pdf.bytes(),
            Some((verified.synctex.bytes(), "", None)),
            Some(2),
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap();
    assert!(first_page.matched_page.is_none());
    assert!(
        first_page
            .raster
            .is_some_and(|page| page.physical_page == 1 && page.png == draft)
    );
    let matched = runner
        .inspect_with_preview(
            verified.pdf.bytes(),
            Some((verified.synctex.bytes(), &anchor, Some(&focus))),
            Some(2),
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap();
    assert_eq!(matched.matched_page, Some(2));
    assert!(matched.raster.is_none());

    let slot = Arc::new(tokio::sync::Semaphore::new(1));
    let workers = Arc::new(tokio::sync::Semaphore::new(1));
    let mut first_raster = None;
    let unpredicted = crate::build::converge_observed(
        &runner,
        &snapshot,
        &token,
        crate::build::BuildPreview {
            first: Some((&anchor, Some(&focus))),
            verified: Some((&anchor, Some(&focus))),
            inspection_slot: Some(&slot),
            helper_slot: Some(&workers),
            prefer_verified_raster: true,
            ..Default::default()
        },
        |_, _, page| first_raster = page,
    )
    .unwrap();
    assert_eq!(unpredicted.pdf.sha256, verified.pdf.sha256);
    assert_eq!(unpredicted.synctex.sha256, verified.synctex.sha256);
    let (first_pdf, first_map) = clean_draft.unwrap();
    assert_eq!(first_pdf, unpredicted.pdf.sha256);
    assert_ne!(first_map, unpredicted.synctex.sha256);
    let geometry = |page: &Page| (page.number, page.width_pt, page.height_pt);
    assert!(
        unpredicted.manifest.pages.iter().map(geometry).eq(verified
            .manifest
            .pages
            .iter()
            .map(geometry))
    );
    assert_eq!(first_raster.unwrap().png, final_page.png);
    assert_eq!(unpredicted.verified_page.unwrap().png, final_page.png);
    assert_eq!(slot.available_permits(), 1);
    assert_eq!(workers.available_permits(), 1);

    let mut references = snapshot.clone();
    let source = std::str::from_utf8(snapshot.file("main.tex").unwrap()).unwrap();
    let source = source
        .replace("The first page", "\\label{first}The first page")
        .replace(
            "The second page is part of the complete document.",
            "The complete document starts on page \\pageref{first}.",
        );
    references
        .replace_file("main.tex", source.into_bytes(), &profile)
        .unwrap();
    let mut provisional = None;
    let verified = crate::build::converge_observed(
        &runner,
        &references,
        &token,
        crate::build::BuildPreview {
            first: Some((&anchor, Some(&focus))),
            verified: Some((&anchor, Some(&focus))),
            ..Default::default()
        },
        |_, _, page| provisional = page,
    )
    .unwrap();
    let provisional = provisional.unwrap();
    let final_page = verified.verified_page.unwrap();
    assert_eq!(provisional.physical_page, 2);
    assert_eq!(final_page.physical_page, 2);
    assert!(final_page.png != provisional.png);
    assert!(
        final_page.png
            == runner
                .raster_page_number(
                    verified.pdf.bytes(),
                    2,
                    Instant::now() + Duration::from_secs(8),
                    &token,
                )
                .unwrap()
                .png
    );

    let changing = tempfile::tempdir().unwrap();
    let changing = fixture(
        changing.path(),
        &profile,
        r"\documentclass{article}
\IfFileExists{main.aux}{\def\bodytext{Final pass.}}{\def\bodytext{First pass.}}
\begin{document}
\bodytext
\end{document}
",
    );
    let focus = Anchor {
        path: "main.tex".into(),
        line: 4,
        column: 1,
    };
    let anchor = sync_anchor(&changing, Some(&focus)).unwrap();
    let token_for_change = Cancellation::default();
    let mut first_digest = None;
    let changed = crate::build::converge_observed(
        &runner,
        &changing,
        &token_for_change,
        crate::build::BuildPreview {
            first: Some((&anchor, Some(&focus))),
            verified: Some((&anchor, Some(&focus))),
            inspection_slot: Some(&slot),
            ..Default::default()
        },
        |pdf, _, _| first_digest = Some(pdf.sha256),
    )
    .unwrap();
    assert_ne!(first_digest.unwrap(), changed.pdf.sha256);
    assert_eq!(slot.available_permits(), 1);
    let final_page = runner
        .raster_page_number(
            changed.pdf.bytes(),
            1,
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap();
    assert!(
        changed
            .verified_page
            .is_some_and(|page| page.png == final_page.png)
    );
    let staged = runner.stage_source(&changing, &token).unwrap();
    let (reader, writer) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
    let aux = changed.feedback.root_aux_without_helpers("main").unwrap();
    assert_eq!(rustix::io::write(&writer, aux).unwrap(), aux.len());
    drop(writer);
    let streamed = runner
        .tex_staged_observed(
            &staged,
            Some(TexInput::RootAux(reader)),
            LIMITS.verification,
            Instant::now() + Duration::from_secs(8),
            &token,
            (None, TexObservers::default()),
        )
        .unwrap();
    assert_eq!(streamed.artifacts[0].sha256, changed.pdf.sha256);
    assert_eq!(streamed.artifacts[3].sha256, changed.synctex.sha256);
    assert_eq!(
        streamed.feedback.digest(None),
        changed.feedback.digest(None)
    );
    let workers = Arc::new(tokio::sync::Semaphore::new(1));
    let predicted = crate::build::converge_observed(
        &runner,
        &changing,
        &Cancellation::default(),
        crate::build::BuildPreview {
            verified: Some((&anchor, Some(&focus))),
            second: Some(crate::build::PredictedPass {
                seed: changed.feedback.clone(),
                permit: workers.clone().try_acquire_owned().unwrap(),
                raster: PredictedRaster::FirstPage,
            }),
            inspection_slot: Some(&slot),
            ..Default::default()
        },
        |_, _, _| {},
    )
    .unwrap();
    assert_eq!(predicted.pdf.sha256, changed.pdf.sha256);
    assert_eq!(predicted.synctex.sha256, changed.synctex.sha256);
    assert_eq!(slot.available_permits(), 1);
    assert_eq!(workers.available_permits(), 1);
    assert!(
        predicted
            .verified_page
            .is_some_and(|page| page.png == final_page.png)
    );

    let large = tempfile::tempdir().unwrap();
    let figure = fs::File::create(large.path().join("figure.png")).unwrap();
    let (width, height) = (1600, 1400);
    let mut encoder = png::Encoder::new(figure, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut state = 0x12345678_u32;
    let pixels: Vec<_> = (0..width * height * 3)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
    let large = fixture(
        large.path(),
        &profile,
        r"\documentclass{article}
\usepackage{graphicx}
\begin{document}
\includegraphics[width=2in]{figure.png}
\end{document}
",
    );
    let (image, pass) = runner
        .initial_preview_image(&large, &Cancellation::default())
        .unwrap();
    assert!(matches!(image, preview::PreviewImage::Rgb { .. }));
    assert!(
        pass.is_none(),
        "an oversized artifact must leave a provisional raster"
    );

    let undeclared = tempfile::tempdir().unwrap();
    let undeclared = fixture(
        undeclared.path(),
        &profile,
        r"\documentclass{article}
\begin{document}
\newwrite\probe
\immediate\openout\probe=probe.tmp\relax
\immediate\write\probe{undeclared output}
\immediate\closeout\probe
Provisional text.
\end{document}
",
    );
    let (_, pass) = runner
        .initial_preview_image(&undeclared, &Cancellation::default())
        .unwrap();
    assert!(pass.is_none());
    let rejected = crate::build::converge(&runner, &undeclared, &Cancellation::default())
        .err()
        .unwrap();
    assert_eq!(rejected.code, ErrorCode::UnsupportedFeedback);

    #[cfg(feature = "texyon-preview")]
    if runner.supports_texyon() {
        check_resident_document_edits(&runner, &profile, &token);
    }
}

#[cfg(feature = "texyon-preview")]
fn check_resident_document_edits(runner: &Runner, profile: &Profile, token: &Cancellation) {
    let project = tempfile::tempdir().unwrap();
    let original = "\\documentclass{article}\n\\begin{document}\nOriginal page.\n\\newpage\n\\input{part}\n\\end{document}\n";
    fs::write(project.path().join("part.tex"), "Original included text.\n").unwrap();
    let mut snapshot = fixture(project.path(), profile, original);
    let main = Anchor {
        path: "main.tex".into(),
        line: 3,
        column: 1,
    };
    let included = Anchor {
        path: "part.tex".into(),
        line: 1,
        column: 1,
    };
    let mut worker = runner
        .start_texyon(&snapshot, None, &main, LIMITS.preview, token)
        .unwrap();
    worker.prime(&main, token).unwrap();
    let render = |worker: &mut Texyon, snapshot: &Snapshot, focus, page| {
        let (index, image) = worker.render(snapshot, focus).unwrap().unwrap();
        assert_eq!(index, page);
        let PreviewImage::Rgba { pixels, .. } = image else {
            panic!("expected resident RGBA preview");
        };
        pixels
    };
    let first = render(&mut worker, &snapshot, &main, 1);
    let second = render(&mut worker, &snapshot, &included, 2);
    snapshot
        .replace_file(
            "main.tex",
            original
                .replace("Original page.", "Edited primary page.")
                .into_bytes(),
            profile,
        )
        .unwrap();
    snapshot
        .replace_file("part.tex", b"Edited included text.\n".to_vec(), profile)
        .unwrap();
    assert!(render(&mut worker, &snapshot, &main, 1) != first);
    assert!(render(&mut worker, &snapshot, &included, 2) != second);
}

#[test]
#[ignore = "requires the locked academic XeLaTeX runtime and rootless gVisor"]
fn native_xelatex_bibliography_prediction_matches_clean_verification() {
    let profile = Profile::resolve("tl-xe-academic-1").unwrap();
    let runner = native(&profile);
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("refs.bib"),
        "@book{one,author={First Author},title={First Book},year={2021}}\n\
         @book{two,author={Second Author},title={Second Book},year={2022}}\n",
    )
    .unwrap();
    let document = |body: &str| {
        format!(
            "\\documentclass{{article}}\n\\usepackage[backend=biber]{{biblatex}}\n\
             \\addbibresource{{refs.bib}}\n\\begin{{document}}\n{body}\n\
             \\printbibliography\n\\end{{document}}\n"
        )
    };
    let original = fixture(project.path(), &profile, &document(r"Original \cite{one}."));
    let verify = |snapshot: &Snapshot, preview| {
        crate::build::converge_observed(
            &runner,
            snapshot,
            &Cancellation::default(),
            preview,
            |_, _, _| {},
        )
        .unwrap()
    };
    let previous = verify(&original, crate::build::BuildPreview::default());
    let prior = previous
        .feedback
        .files()
        .find_map(|(path, bytes)| (path == "main.bbl").then_some(bytes))
        .unwrap();
    let slot = Arc::new(tokio::sync::Semaphore::new(1));
    for (body, bibliography_matches) in [
        (r"Edited text \cite{one}.", true),
        (r"Edited citation \cite{two}.", false),
    ] {
        let mut edited = original.clone();
        edited
            .replace_file("main.tex", document(body).into_bytes(), &profile)
            .unwrap();
        let clean = verify(&edited, crate::build::BuildPreview::default());
        let actual = clean
            .feedback
            .files()
            .find_map(|(path, bytes)| (path == "main.bbl").then_some(bytes))
            .unwrap();
        assert_eq!(prior == actual, bibliography_matches);
        let predicted = verify(
            &edited,
            crate::build::BuildPreview {
                prior_bibliography: Some(prior),
                helper_slot: Some(&slot),
                ..Default::default()
            },
        );
        assert_eq!(predicted.pdf.sha256, clean.pdf.sha256);
        assert_eq!(predicted.synctex.sha256, clean.synctex.sha256);
        assert_eq!(predicted.feedback.digest(None), clean.feedback.digest(None));
        assert_eq!(slot.available_permits(), 1);
    }
}

#[test]
#[ignore = "requires the locked academic XeLaTeX runtime and rootless gVisor"]
fn native_xelatex_clean_replay_matches_serial_thesis_verification() {
    let profile = Profile::resolve("tl-xe-academic-1").unwrap();
    let runner = native(&profile);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compatibility/patras");
    let original = Snapshot::capture(&root, "main.tex", &profile).unwrap();
    let path = "content/introduction.tex";
    let source = std::str::from_utf8(original.file(path).unwrap()).unwrap();
    let main = std::str::from_utf8(original.file("main.tex").unwrap()).unwrap();
    let bibliography = std::str::from_utf8(original.file("thesis.bib").unwrap()).unwrap();
    let focus = Anchor {
        path: path.into(),
        line: 8,
        column: 1,
    };
    let workers = Arc::new(tokio::sync::Semaphore::new(1));
    let inspection = Arc::new(tokio::sync::Semaphore::new(1));
    let verify = |snapshot: &Snapshot, argument: Option<&str>| {
        let preview = argument.map_or_else(crate::build::BuildPreview::default, |argument| {
            crate::build::BuildPreview {
                verified: Some((argument, Some(&focus))),
                helper_slot: Some(&workers),
                inspection_slot: Some(&inspection),
                ..Default::default()
            }
        });
        crate::build::converge_observed(
            &runner,
            snapshot,
            &Cancellation::default(),
            preview,
            |_, _, _| {},
        )
        .unwrap()
    };
    let replay = |snapshot: &Snapshot| {
        let argument = sync_anchor(snapshot, Some(&focus)).unwrap();
        verify(snapshot, Some(&argument))
    };
    let original_pdf = replay(&original);
    for (name, file, changed) in [
        (
            "prose",
            path,
            source.replacen(
                "Lorem ipsum dolor sit amet,",
                "Updated observations. Lorem ipsum dolor sit amet,",
                1,
            ),
        ),
        (
            "Greek prose",
            path,
            source.replacen(
                "Lorem ipsum",
                "\u{03a0}\u{03b1}\u{03c4}\u{03c1}\u{03ce}\u{03bd} ipsum",
                1,
            ),
        ),
        (
            "pagination",
            path,
            format!("\\newpage\\null\\newpage\n{source}"),
        ),
        (
            "preamble",
            "main.tex",
            main.replacen("left=1.25in", "left=1.15in", 1),
        ),
        (
            "bibliography",
            "thesis.bib",
            bibliography.replacen("2001-01-01", "2002-01-01", 1),
        ),
    ] {
        let mut edited = original.clone();
        edited
            .replace_file(file, changed.into_bytes(), &profile)
            .unwrap();
        let serial = verify(&edited, None);
        let predicted = replay(&edited);
        assert_ne!(predicted.pdf.sha256, original_pdf.pdf.sha256, "{name}");
        assert_eq!(predicted.pdf.sha256, serial.pdf.sha256, "{name}");
        assert_eq!(predicted.synctex.sha256, serial.synctex.sha256, "{name}");
        let geometry = |page: &Page| (page.number, page.width_pt, page.height_pt);
        assert!(
            predicted.manifest.pages.iter().map(geometry).eq(serial
                .manifest
                .pages
                .iter()
                .map(geometry)),
            "{name}"
        );
        assert_eq!(
            predicted.feedback.digest(None),
            serial.feedback.digest(None),
            "{name}"
        );
        assert_eq!(inspection.available_permits(), 1);
    }
}

#[test]
#[ignore = "requires the locked academic XeLaTeX runtime and rootless gVisor"]
fn native_xelatex_rerenders_an_oversized_prediction_in_full() {
    let profile = Profile::resolve("tl-xe-academic-1").unwrap();
    let runner = native(&profile);
    let project = tempfile::tempdir().unwrap();
    let snapshot = fixture(
        project.path(),
        &profile,
        r"\documentclass{article}
\usepackage[paperwidth=20in,paperheight=8in]{geometry}
\begin{document}
The verified page is wider than the predicted raster slice.
\end{document}
",
    );
    let token = Cancellation::default();
    let clean = crate::build::converge(&runner, &snapshot, &token).unwrap();
    let expected = runner
        .raster_page_number(
            clean.pdf.bytes(),
            1,
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap();
    assert!(expected.width > PREDICTED_RASTER_SLICE);
    let focus = Anchor {
        path: "main.tex".into(),
        line: 4,
        column: 1,
    };
    let anchor = sync_anchor(&snapshot, Some(&focus)).unwrap();
    let workers = Arc::new(tokio::sync::Semaphore::new(1));
    let inspection = Arc::new(tokio::sync::Semaphore::new(1));
    let mut provisional_pdf = None;
    let predicted = crate::build::converge_observed(
        &runner,
        &snapshot,
        &token,
        crate::build::BuildPreview {
            first: Some((&anchor, Some(&focus))),
            verified: Some((&anchor, Some(&focus))),
            second: Some(crate::build::PredictedPass {
                seed: clean.feedback.clone(),
                permit: workers.try_acquire_owned().unwrap(),
                raster: PredictedRaster::Bounded,
            }),
            inspection_slot: Some(&inspection),
            prefer_verified_raster: true,
            ..Default::default()
        },
        |pdf, _, page| {
            assert!(page.is_none());
            provisional_pdf = Some(pdf.sha256);
        },
    )
    .unwrap();
    assert_eq!(provisional_pdf, Some(clean.pdf.sha256));
    let page = predicted
        .verified_page
        .expect("full verified page after the slice reaches its limit");
    assert_eq!(page.width, expected.width);
    assert!(page.png == expected.png);
}

#[test]
#[ignore = "requires the locked image and a host with rootless gVisor and cgroup v2"]
fn native_pass_reports_real_artifacts_and_document_errors() {
    let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
    let runner = native(&profile);
    let work = runner.job_dir("hlatex-fixture-").unwrap();
    let source = work.path();
    fs::write(source.join("chapter 1.tex"), "The square is \\(x^2\\).\n").unwrap();
    let good = fixture(
        source,
        &profile,
        r#"%&intentionally-unavailable
\documentclass{article}
\begin{document}
\immediate\write18{touch /out/disabled}
\input{"chapter 1.tex"}
\end{document}
"#,
    );
    let token = Cancellation::default();
    let report = runner.run_pass(&good, Budget::Preview, &token).unwrap();
    assert_eq!(report.pages.len(), 1);
    assert!(matches!(report.quality, Quality::Provisional));
    assert!(
        report
            .dependencies
            .iter()
            .any(|entry| entry.origin == Origin::Project && entry.path == "chapter 1.tex")
    );
    let find = |name| {
        report
            .artifacts
            .iter()
            .find(|artifact| artifact.name == name)
            .unwrap()
            .bytes()
    };
    assert!(find("pdf").starts_with(b"%PDF-"));
    assert!(find("synctex").starts_with(&[0x1f, 0x8b]));
    assert!(find("fls").starts_with(b"PWD /src\n"));
    assert!(String::from_utf8_lossy(find("log")).contains("disabled"));
    assert!(!find("stdout").is_empty());
    assert!(
        report
            .artifacts
            .iter()
            .any(|artifact| artifact.name == "stderr")
    );
    println!(
        "one page, PDF/log/recorder/SyncTeX returned, first-line format override and shell escape disabled"
    );

    fs::write(source.join("chapter 1.tex"), "\\unknowncommand\n").unwrap();
    let undefined = fixture(
        source,
        &profile,
        r#"\documentclass{article}
\begin{document}
\input{"chapter 1.tex"}
\end{document}
"#,
    );
    let error = runner
        .run_pass(&undefined, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UndefinedControlSequence, "{error}");
    let location = error.location.unwrap();
    assert_eq!(location.path, "chapter 1.tex");
    assert_eq!(location.line, Some(1));
    let brace = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\begin{document}\n\\textbf{unclosed",
    );
    let error = runner
        .run_pass(&brace, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TexFailed, "{error}");
    let missing = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\begin{document}\n\\input{not-there}\n\\end{document}\n",
    );
    let error = runner
        .run_pass(&missing, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::MissingInput, "{error}");

    let big = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\pdfpagewidth=10000pt\n\\pdfpageheight=10000pt\n\\begin{document}Large page.\\end{document}\n",
    );
    let error = runner
        .run_pass(&big, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::OutputLimit, "{error}");
    assert_eq!(error.stage, Stage::Pdf);
    println!(
        "TeX errors retained their cause and source location; oversized PDFs failed isolated inspection"
    );

    fs::create_dir(source.join("included")).unwrap();
    fs::write(source.join("included/part.tex"), "A nested include.\n").unwrap();
    let nested = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\begin{document}\n\\include{included/part}\n\\end{document}\n",
    );
    let verified = crate::build::converge(&runner, &nested, &token).unwrap();
    assert_eq!(verified.manifest.pages.len(), 1);
    assert!(
        verified
            .feedback
            .files()
            .any(|(path, _)| path == "included/part.aux")
    );
}

#[test]
#[ignore = "requires the locked image and a host with rootless gVisor and cgroup v2"]
fn native_isolation_limits_and_teardown() {
    let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
    let runner = native(&profile);
    let source = runner.job_dir("hlatex-fixture-").unwrap();
    fs::set_permissions(source.path(), Permissions::from_mode(0o755)).unwrap();
    fs::write(source.path().join("sentinel"), b"original").unwrap();
    let token = Cancellation::default();
    let limits = JobLimits {
        scratch_bytes: 17 * MIB,
        ..LIMITS.preview
    };
    let run = |script: &str, seconds, cancellation: &Cancellation| {
        let bundle = runner.job_dir("hlatex-scope-test-").unwrap();
        let path = bundle.path().to_owned();
        let spec = runner.spec(source.path(), None, &["/bin/sh", "-ec", script], limits);
        let result = runner.launch(
            bundle,
            spec,
            limits,
            Instant::now() + Duration::from_secs(seconds),
            cancellation,
            8192,
        );
        assert!(!path.exists(), "bundle survived: {path:?}");
        result
    };
    let first = completed(run(r#"
test "$(/usr/bin/id -u)" = 65534
/usr/bin/awk 'NR > 2 && $1 != "lo:" { exit 1 }' /proc/net/dev
/usr/bin/awk '$2 == "/" || $2 == "/src" { if ($4 !~ /(^|,)ro(,|$)/) exit 1; count++ } END { if (count != 2) exit 1 }' /proc/mounts
/usr/bin/grep -Eq '^Max processes +32 +32 +processes' /proc/self/limits
test ! -e /run/docker.sock
if touch /src/forbidden || touch /forbidden; then exit 1; fi
test ! -e /out/marker
touch /out/marker
if head -c 2097152 /dev/zero > /out/capped; then exit 1; fi
test "$(stat -c '%s' /out/capped)" -le 1048576
echo ISOLATION_OK
"#, 5, &token).unwrap()).unwrap();
    assert!(first.stdout.data.ends_with(b"ISOLATION_OK\n"));
    assert_eq!(
        fs::read(source.path().join("sentinel")).unwrap(),
        b"original"
    );
    assert!(!source.path().join("forbidden").exists());
    completed(run("test ! -e /out/marker", 5, &token).unwrap()).unwrap();

    let task_bundle = runner.job_dir("hlatex-scope-test-").unwrap();
    let task_path = task_bundle.path().to_owned();
    let task_limits = JobLimits {
        processes: 4,
        ..limits
    };
    let task_spec = runner.spec(
        source.path(),
        None,
        &[
            "/bin/sh",
            "-ec",
            r#"
/usr/bin/grep -Eq '^Max processes +4 +4 +processes' /proc/self/limits
echo GUEST_LIMIT_INSTALLED
i=0
while [ "$i" -lt 8 ]; do
    sleep 10 &
    i=$((i + 1))
done
echo PROCESS_LIMIT_MISSING
"#,
        ],
        task_limits,
    );
    let pids = runner
        .launch(
            task_bundle,
            task_spec,
            task_limits,
            Instant::now() + Duration::from_secs(5),
            &token,
            8192,
        )
        .unwrap()
        .captured;
    assert!(!task_path.exists());
    assert!(matches!(pids.stop, Stop::Exited(status) if !status.success()));
    assert!(
        pids.stdout.data.ends_with(b"GUEST_LIMIT_INSTALLED\n"),
        "stdout: {}; stderr: {}",
        String::from_utf8_lossy(&pids.stdout.data),
        String::from_utf8_lossy(&pids.stderr.data),
    );
    let error = String::from_utf8_lossy(&pids.stderr.data);
    assert!(
        error.contains("Cannot fork")
            || error.contains("Resource temporarily unavailable")
            || error.contains("Cannot allocate memory"),
        "{error}"
    );
    println!(
        "loopback only, read-only mounts, no persisted scratch, bounded tmpfs and guest process count"
    );

    let sleep = "setsid /usr/bin/sleep 30 & echo CHILD_STARTED; wait";
    let timed = run(sleep, 1, &token).unwrap();
    assert!(timed.captured.stdout.data.ends_with(b"CHILD_STARTED\n"));
    assert_eq!(check_stop(timed).err().unwrap().code, ErrorCode::TimeLimit);
    let cancellation = Cancellation::default();
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(650));
            cancellation.cancel();
        });
        let cancelled = run(sleep, 5, &cancellation).unwrap();
        assert!(cancelled.captured.stdout.data.ends_with(b"CHILD_STARTED\n"));
        assert_eq!(
            check_stop(cancelled).err().unwrap().code,
            ErrorCode::Cancelled
        );
    });
    println!("timeout and cancellation removed jobs whose children created separate sessions");
}

#[test]
#[ignore = "requires the locked image and a host with rootless gVisor and cgroup v2"]
fn native_bibtex_deadline_preserves_feedback() {
    let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
    let runner = native(&profile);
    let work = runner.job_dir("hlatex-helper-test-").unwrap();
    let source = work.path();
    fs::write(
        source.join("refs.bib"),
        b"@book{probe,title={Probe},year={2025}}\n",
    )
    .unwrap();
    fs::write(
        source.join("loop.bst"),
        b"ENTRY { title } {} {}\nFUNCTION {spin} { { #1 } 'skip$ while$ }\nREAD\nEXECUTE {spin}\n",
    )
    .unwrap();
    let snapshot = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\begin{document}Probe\\end{document}\n",
    );
    let mut feedback = Feedback::from_files(
        [(
            "main.aux".into(),
            b"\\citation{probe}\n\\bibstyle{loop}\n\\bibdata{refs}\n".to_vec(),
        )]
        .into(),
        snapshot.manifest(),
    )
    .unwrap();
    let token = Cancellation::default();
    let staged = runner.stage_source(&snapshot, &token).unwrap();
    let error = runner
        .helper(
            Helper::Bibtex,
            &staged,
            &mut feedback,
            LIMITS.preview,
            Instant::now() + Duration::from_secs(2),
            &token,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TimeLimit, "{error}");
    assert!(feedback.helper_output("main", "bbl").is_none());
}

#[test]
#[ignore = "requires the locked image and a host with rootless gVisor and cgroup v2"]
fn native_staged_source_is_reused_only_after_its_lease_ends() {
    let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
    let runner = native(&profile);
    let source = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("unused.bin"),
        vec![0; STAGING_CACHE_BYTES as usize],
    )
    .unwrap();
    let snapshot = fixture(source.path(), &profile, "First revision");
    let token = Cancellation::default();
    let first = runner
        .stage_source_for_build(&snapshot, &token, true)
        .unwrap();
    let retained = first.path();

    let mut edited = snapshot.clone();
    edited
        .replace_file("main.tex", b"Second revision".to_vec(), &profile)
        .unwrap();
    let concurrent = runner
        .stage_source_for_build(&edited, &token, true)
        .unwrap();
    assert_ne!(concurrent.path(), retained);
    assert_eq!(
        fs::read(first.path().join("main.tex")).unwrap(),
        b"First revision"
    );
    drop(first);
    let refreshed = runner
        .stage_source_for_build(&edited, &token, true)
        .unwrap();
    assert_eq!(refreshed.path(), retained);
    assert_eq!(
        fs::read(refreshed.path().join("main.tex")).unwrap(),
        b"Second revision"
    );
    assert_eq!(
        fs::read(concurrent.path().join("main.tex")).unwrap(),
        b"Second revision"
    );
}
