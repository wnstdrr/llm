use super::*;

#[test]
fn collects_instructions_from_general_to_specific() {
    let dir = tempfile::tempdir().unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("AGENTS.md", "outside the repository");
    write("user/AGENTS.md", "mine");
    write("repo/AGENTS.md", "top");
    write("repo/.git/HEAD", "");
    write("repo/a/AGENTS.md", "  \n");
    write("repo/a/b/AGENTS.md", &"long ".repeat(100));

    let user = dir.path().join("user");
    let found = instructions(&dir.path().join("repo/a/b"), Some(&user), 50);
    let position = |text| found.text.find(text).unwrap();
    assert!(position("mine") < position("top") && position("top") < position("long"));
    assert!(!found.text.contains("outside"));
    assert_eq!(found.files.len(), 3);
    assert!(found.shortened && found.text.len() < 500);

    // Without a repository, only the workspace itself counts.
    let found = instructions(&user, None, 50);
    assert_eq!(found.files, [user.join("AGENTS.md")]);
    assert!(!found.shortened);
    let none = instructions(&dir.path().join("empty"), None, 50);
    assert_eq!(none.text, "");
}
