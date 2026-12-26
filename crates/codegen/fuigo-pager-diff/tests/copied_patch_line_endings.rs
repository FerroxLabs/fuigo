//! A patch copied from an edit describes exactly the edit made: `git apply` gives the edited file, or refuses.

use std::path::Path;
use std::sync::Arc;

use agent_client_protocol as acp;
use fuigo_pager_diff::{
    DiffHunk, build_diff_hunks, diff_hunks_to_patch, edit_details_omitted, extract_edit_hunks,
    stitch_overlapping_hunks,
};
use fuigo_tools::computer::local::LocalFs;
use fuigo_tools::implementations::fuigo_build::search_replace::{
    SearchReplaceInput, SearchReplaceTool,
};
use fuigo_tools::notification::ToolNotificationHandle;
use fuigo_tools::types::output::{SearchReplaceEditsApplied, SearchReplaceOutput, ToolOutput};
use fuigo_tools::types::resources::{Cwd, FileSystem, NotificationHandle, Resources};
use fuigo_tools::types::template_renderer::TemplateRenderer;
use fuigo_tools::types::tool_metadata::test_ctx;

/// `(old_string, new_string, replace_all)`
type Edit<'a> = (&'a str, &'a str, bool);

/// Run the real tool on `dir/f.txt`; `None` when it made no edit.
async fn edit(dir: &Path, one: Edit<'_>) -> Option<Vec<DiffHunk>> {
    Some(build_diff_hunks(&apply(dir, one).await?.edits.details))
}

async fn apply(dir: &Path, (old, new, replace_all): Edit<'_>) -> Option<SearchReplaceEditsApplied> {
    let mut resources = Resources::new();
    resources.insert(Cwd(dir.to_path_buf()));
    resources.insert(FileSystem(Arc::new(LocalFs)));
    resources.insert(NotificationHandle(ToolNotificationHandle::noop()));
    resources.insert(TemplateRenderer::new(
        Default::default(),
        Default::default(),
    ));
    let input = SearchReplaceInput {
        file_path: "f.txt".to_string(),
        old_string: old.to_string(),
        new_string: new.to_string(),
        replace_all,
    };
    let output =
        fuigo_tool_runtime::Tool::run(&SearchReplaceTool, test_ctx(resources.into_shared()), input)
            .await
            // Several matches without replace_all: these bare resources cannot render the refusal's text.
            .ok()?;
    match output {
        SearchReplaceOutput::EditsApplied(applied) => Some(applied),
        _ => None,
    }
}

struct Run {
    patch: String,
    edited: Vec<u8>,
    /// What `git apply` made of the old file; `None` when it refused.
    applied: Option<Vec<u8>>,
}

/// Make the edits one after another, merge their hunks as the pager does, and apply the patch to the old file.
async fn run(before: &str, edits: &[Edit<'_>]) -> Option<Run> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f.txt");
    std::fs::write(&file, before).unwrap();
    let mut hunks = Vec::new();
    for &one in edits {
        let new_hunks = edit(dir.path(), one).await?;
        if hunks.is_empty() {
            hunks = new_hunks;
        } else {
            hunks.extend(new_hunks);
            hunks = stitch_overlapping_hunks(hunks);
        }
    }
    let edited = std::fs::read(&file).unwrap();
    let patch = diff_hunks_to_patch("f.txt", &hunks);
    std::fs::write(&file, before).unwrap();
    std::fs::write(dir.path().join("p.patch"), &patch).unwrap();
    let output = std::process::Command::new("git")
        .args(["-c", "core.autocrlf=false", "apply", "p.patch"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let applied = output
        .status
        .success()
        .then(|| std::fs::read(&file).unwrap());
    Some(Run {
        patch,
        edited,
        applied,
    })
}

async fn assert_exact(before: &str, edits: &[Edit<'_>]) -> String {
    let run = run(before, edits).await.expect("the edit is made");
    assert_eq!(
        run.applied.as_deref().map(String::from_utf8_lossy),
        Some(String::from_utf8_lossy(&run.edited)),
        "{before:?} {edits:?}\n{:?}",
        run.patch
    );
    run.patch
}

/// The same case with LF and with CRLF endings: apart from the carriage returns both patches are the same text.
async fn assert_exact_lf_and_crlf(before: &str, edits: &[Edit<'_>]) {
    let lf = assert_exact(before, edits).await;
    assert!(!lf.contains('\r'), "{lf:?}");
    let crlf = assert_exact(&before.replace('\n', "\r\n"), edits).await;
    assert_eq!(crlf.replace('\r', ""), lf);
}

#[tokio::test]
async fn copied_patches_make_exactly_the_edit() {
    let cases: &[(&str, Edit<'_>)] = &[
        ("one\ntwo\nthree\n", ("two", "2\nand a half", false)),
        ("one\ntwo\nthree", ("two", "2\nand a half", false)),
        ("one\ntwo", ("two", "2\nand a half", false)),
        // A line's text replaced with nothing leaves an empty line.
        ("one\ntwo\nthree\n", ("two", "", false)),
        ("one\n  two\nthree\n", ("two", "", false)),
        ("one\ntwo\n", ("two", "", false)),
        // A change in the middle of a line.
        ("a\nlet x = foo(1);\nb\n", ("foo", "bar", false)),
        // Whole lines removed, joined and added.
        ("one\ntwo\nthree\nfour\nfive\nsix\n", ("two\n", "", false)),
        ("one\ntwo\nthree\nfour\n", ("two\n", "2", false)),
        ("one\ntwo\nthree\n", ("two", "2\n", false)),
        // First and last line, with and without the final newline.
        ("one\ntwo\nthree\n", ("one", "1", false)),
        ("one\ntwo\nthree\n", ("three", "3", false)),
        ("one\ntwo\nthree", ("three", "3", false)),
        ("one\ntwo", ("two", "2\n", false)),
        ("one\ntwo\n", ("two\n", "2", false)),
        ("one x\ntwo", ("one", "1", false)),
        // Blank lines next to the change.
        ("a\nb\n\nc\n\nd\ne\n", ("c", "C", false)),
        // Several matches close together.
        ("foo foo\nx\n", ("foo", "bar", true)),
        ("a\nfoo\nfoo\nb\nfoo\nc\n", ("foo", "bar\nbaz", true)),
        (
            "foo\n1\n2\n3\n4\nfoo\n5\n6\n7\n8\n9\n10\nfoo\n",
            ("foo", "", true),
        ),
    ];
    for &(before, one) in cases {
        assert_exact_lf_and_crlf(before, &[one]).await;
    }
}

#[tokio::test]
async fn two_edits_merged_into_one_patch_make_exactly_both() {
    let long = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\nm\nn\no\np\n";
    for edits in [
        // Neighbouring lines, then far apart, the later edit above the earlier one.
        [("h", "H", false), ("i", "I", false)],
        [("n", "N", false), ("b", "B\nbb\nbbb", false)],
    ] {
        assert_exact_lf_and_crlf(long, &edits).await;
    }
}

/// Fixed-seed generator, so a failure repeats.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % n
    }

    /// An edit of `text`: a piece of it, replaced with something short.
    fn edit(&mut self, text: &str) -> (String, &'static str, bool) {
        let start = self.below(text.len());
        let end = start + 1 + self.below((text.len() - start).min(6));
        let new = ["", "X", "X\n", "\n", "X\nY", "X\nY\n", "foo"][self.below(7)];
        (text[start..end].to_string(), new, self.below(2) == 0)
    }
}

#[tokio::test]
async fn random_patches_are_exact_or_refused_never_wrong() {
    let mut rng = Rng(1);
    let (mut single, mut merged, mut merged_refused) = (0, 0, 0);
    for case in 0..600 {
        let lf: String = (0..2 + rng.below(40))
            .map(|_| ['a', 'b', 'a', 'b', ' ', '\n', '\n'][rng.below(7)])
            .collect();
        // LF, CRLF, or each line its own.
        let before = match case % 3 {
            0 => lf.clone(),
            1 => lf.replace('\n', "\r\n"),
            _ => lf
                .split_inclusive('\n')
                .map(|line| match rng.below(2) {
                    0 => line.replace('\n', "\r\n"),
                    _ => line.to_string(),
                })
                .collect(),
        };
        let first = rng.edit(&lf);
        let mut edits = vec![(first.0.as_str(), first.1, first.2)];
        let second;
        if case % 2 == 0 {
            let after = if first.2 {
                lf.replace(&first.0, first.1)
            } else {
                lf.replacen(&first.0, first.1, 1)
            };
            if after.is_empty() {
                continue;
            }
            second = rng.edit(&after);
            edits.push((second.0.as_str(), second.1, second.2));
        }
        // No result: the tool refused the edit (several matches without replace_all, or nothing to change).
        let Some(run) = run(&before, &edits).await else {
            continue;
        };
        if run.edited == before.as_bytes() {
            continue;
        }
        if let Some(applied) = &run.applied {
            assert_eq!(
                String::from_utf8_lossy(applied),
                String::from_utf8_lossy(&run.edited),
                "case {case}: {before:?} {edits:?}\n{:?}",
                run.patch
            );
        }
        if edits.len() == 1 {
            single += 1;
            assert!(
                run.applied.is_some() || case % 3 == 2,
                "case {case} refused: {before:?} {edits:?}\n{:?}",
                run.patch
            );
        } else {
            merged += 1;
            merged_refused += usize::from(run.applied.is_none());
        }
    }
    eprintln!("single {single}, merged {merged}, merged refused {merged_refused}");
    assert!(single > 100 && merged > 50, "{single} {merged}");
}

/// The strings a client shows as the edit stay the ones the model sent, however far the details are widened.
#[tokio::test]
async fn the_edit_strings_stay_the_ones_sent() {
    for before in [
        "a\nlet x = foo(1);\nfoo\nb\n",
        "a\r\nlet x = foo(1);\r\nfoo\r\nb\r\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), before).unwrap();
        let (old, new) = ("foo(1);\nfoo", "bar(2);\nbaz");
        let applied = apply(dir.path(), (old, new, false)).await.unwrap();
        assert_eq!(applied.old_string, old);
        assert_eq!(applied.new_string, new);
        assert!(applied.edits.details[0].old_string.starts_with("let x = "));
    }
}

/// A one-line file of 2 MB with many matches: the details are left out, so what clients receive stays small, the
/// terminal still shows the change, and no patch is made from it.
#[tokio::test]
async fn a_huge_line_leaves_the_details_out() {
    let dir = tempfile::tempdir().unwrap();
    let line = format!("{}foo", "x".repeat(4000)).repeat(500);
    std::fs::write(dir.path().join("f.txt"), &line).unwrap();
    let applied = apply(dir.path(), ("foo", "barbaz", true)).await.unwrap();
    let meta = serde_json::to_value(&applied.edits).unwrap();
    let diff = acp::Diff::new("f.txt", applied.new_string.clone())
        .old_text(Some(applied.old_string.clone()))
        .meta(meta.as_object().cloned());
    let output = ToolOutput::SearchReplace(SearchReplaceOutput::EditsApplied(applied));
    let raw = serde_json::to_value(output).unwrap();
    let sent = raw.to_string().len() + meta.to_string().len();
    assert!(sent < 4096, "{sent} bytes");

    let call = acp::ToolCall::new(acp::ToolCallId::new("big"), "f.txt".to_string())
        .raw_output(Some(raw))
        .content(vec![acp::ToolCallContent::Diff(diff)]);
    assert!(edit_details_omitted(&call));
    let (hunks, _) = extract_edit_hunks(&call);
    let shown: Vec<&str> = hunks.iter().flatten().map(|l| l.text.trim_end()).collect();
    assert_eq!(shown, ["foo", "barbaz"]);
}
