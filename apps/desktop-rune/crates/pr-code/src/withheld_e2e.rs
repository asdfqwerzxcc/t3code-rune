use crate::model::DiffPage;
use crate::patch::Page;
use helmr_host::withheld::{
    build_patch_entries, pr_diff_page_reply, raw_diff_section, withheld_file_reply,
};
use helmr_t3shim::diff_page::build_pr_diff_page;
use serde_json::json;

#[test]
fn host_page_through_shim_to_page_read_marks_renamed_too_large_and_spaced_paths() {
    let entries = vec![
        json!({
            "old_path": "old_name.rs",
            "new_path": "new_name.rs",
            "new_file": false,
            "deleted_file": false,
            "renamed_file": true,
            "too_large": true,
            "diff": ""
        }),
        json!({
            "old_path": "huge file.txt",
            "new_path": "huge file.txt",
            "new_file": false,
            "deleted_file": false,
            "renamed_file": false,
            "collapsed": true,
            "diff": ""
        }),
    ];
    let slice = build_patch_entries(&entries);
    assert_eq!(slice.withheld_paths, vec!["new_name.rs", "huge file.txt"]);
    let host_page = pr_diff_page_reply("p1", "acme/api", "gitlab.example.com", slice, None, true);
    let shim_page = build_pr_diff_page(&host_page);
    assert_eq!(shim_page["withheldFilesReadable"], true);
    assert_eq!(shim_page["withheldPaths"], json!(["new_name.rs", "huge file.txt"]));

    let answer: DiffPage = serde_json::from_value(shim_page).expect("shim page decodes");
    let page = Page::read(None, answer);
    let renamed =
        page.files.iter().find(|file| file.path() == "new_name.rs").expect("renamed entry");
    assert!(renamed.is_withheld());
    assert_eq!(renamed.change_type(), "rename-changed");
    assert_eq!(renamed.old_path(), "old_name.rs");
    let spaced =
        page.files.iter().find(|file| file.path() == "huge file.txt").expect("spaced entry");
    assert!(spaced.is_withheld());
    assert_eq!(page.answer.withheld_files_readable, Some(true));
}

#[test]
fn host_expanded_raw_sections_through_shim_load_renamed_and_spaced_files() {
    let raw = concat!(
        "diff --git a/old_name.rs b/new_name.rs\n",
        "similarity index 40%\n",
        "rename from old_name.rs\n",
        "rename to new_name.rs\n",
        "--- a/old_name.rs\n",
        "+++ b/new_name.rs\n",
        "@@ -1 +1 @@\n",
        "-old\n",
        "+new\n",
        "diff --git a/file.txt b/file.txt\n",
        "index 1111111..2222222 100644\n",
        "--- a/file.txt\n",
        "+++ b/file.txt\n",
        "@@ -1 +1 @@\n",
        "-a\n",
        "+b\n",
        "diff --git a/huge file.txt b/huge file.txt\n",
        "index 3333333..4444444 100644\n",
        "--- a/huge file.txt\t\n",
        "+++ b/huge file.txt\t\n",
        "@@ -1 +1 @@\n",
        "-old spaced\n",
        "+new spaced\n",
    );
    let cases = [
        ("new_name.rs", "rename from old_name.rs\nrename to new_name.rs\n", "-old\n+new\n"),
        ("file.txt", "--- a/file.txt\n+++ b/file.txt\n", "-a\n+b\n"),
        (
            "huge file.txt",
            "--- a/huge file.txt\t\n+++ b/huge file.txt\t\n",
            "-old spaced\n+new spaced\n",
        ),
    ];
    for (path, header, hunk) in cases {
        let section =
            raw_diff_section(raw, path).unwrap_or_else(|| panic!("no section for {path}"));
        let host_reply = withheld_file_reply("p1", "acme/api", "gitlab.example.com", path, section);
        let shim_page = build_pr_diff_page(&host_reply);
        assert_eq!(shim_page["withheldFilesReadable"], true);
        let answer: DiffPage = serde_json::from_value(shim_page).expect("expansion decodes");
        let page = Page::read(None, answer);
        let file = page
            .files
            .iter()
            .find(|file| file.path() == path)
            .unwrap_or_else(|| panic!("expanded file {path} missing"));
        assert!(!file.is_withheld(), "{path} still marked withheld");
        assert_eq!(file.diff.hunks.len(), 1, "{path} hunks");
        let patch = page.answer.patch.as_str();
        assert!(patch.contains(header), "{path}: {patch}");
        assert!(patch.contains(hunk), "{path}: {patch}");
        if path == "new_name.rs" {
            assert_eq!(file.change_type(), "rename-changed");
            assert_eq!(file.old_path(), "old_name.rs");
        }
        if path == "file.txt" {
            assert!(!patch.contains("huge file.txt"), "collision served wrong section: {patch}");
        }
    }
}
