use super::*;
use std::fs::File;
use std::os::unix::fs::PermissionsExt;

fn state(root: &str, title: &str) -> State<'static> {
    State {
        root: Cow::Owned(root.into()),
        model: Cow::Owned("m".into()),
        title: Cow::Owned(title.into()),
        tokens: 7,
        outputs: 3,
        messages: Cow::Owned(vec![Message::new("user", "hi")]),
    }
}

#[test]
fn lists_the_sessions_of_a_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().join("llm/sessions");
    let old = |name: &str, days: u64| {
        let time = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        let file = File::options().write(true).open(dir.join(name)).unwrap();
        file.set_modified(time).unwrap();
    };
    assert!(list(&dir, Some(Path::new("/a"))).is_empty());

    for (name, root, title) in [
        ("1.json", "/a", "first"),
        ("2.json", "/a", "second"),
        ("3.json", "/b", "elsewhere"),
        ("4.json", "/a", "forgotten"),
    ] {
        save(&dir.join(name), &state(root, title)).unwrap();
    }
    fs::write(dir.join("broken.json"), "{").unwrap();
    fs::write(dir.join("notes.txt"), "mine").unwrap();
    old("2.json", 2);
    old("4.json", 31);
    old("notes.txt", 31);

    let found = list(&dir, Some(Path::new("/a")));
    let titles: Vec<&str> = found.iter().map(|s| &*s.state.title).collect();
    assert_eq!(titles, ["first", "second"]);
    assert_eq!(found[0].state.messages[0].content, "hi");
    assert_eq!((found[0].state.tokens, found[0].state.outputs), (7, 3));
    assert!(!dir.join("4.json").exists(), "old sessions are deleted");
    assert!(dir.join("notes.txt").exists(), "nothing else is");
}

#[test]
fn only_the_user_can_read_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = new_path(&dir.path().join("sessions"), Path::new("/a"));
    save(&path, &state("/a", "one")).unwrap();
    save(&path, &state("/a", "two")).unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn finds_a_session_by_its_hash() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "0123456789abcdef",
        "0123456700000000",
        "1798566672622-29549",
    ] {
        let path = dir.path().join(format!("{name}.json"));
        save(&path, &state("/a", name)).unwrap();
    }
    let get = |start: &str| {
        find(list(dir.path(), None), start)
            .map(|saved| saved.state.title.into_owned())
            .map_err(|e| e.to_string())
    };
    assert_eq!(get("0123456789ABCDEF").unwrap(), "0123456789abcdef");
    assert_eq!(get("012345670").unwrap(), "0123456700000000");
    // From before there were hashes.
    assert_eq!(get("1798566672622").unwrap(), "1798566672622-29549");
    assert!(get("01234567").unwrap_err().contains("several"));
    assert!(get("ffffffff").unwrap_err().contains("no session"));
}

#[test]
fn every_session_has_its_own_hash() {
    let (dir, root) = (Path::new("/sessions"), Path::new("/a"));
    let hashes: Vec<String> = (0..1000).map(|_| hash(&new_path(dir, root))).collect();
    assert!(hashes.iter().all(|h| h.len() == 16 && is_hash(h)));
    let different: std::collections::HashSet<_> = hashes.iter().collect();
    assert_eq!(different.len(), hashes.len());
    for prompt in ["", "fix it", "continue", "added", "0123456789abcdef0"] {
        assert!(!is_hash(prompt), "{prompt}");
    }
}
