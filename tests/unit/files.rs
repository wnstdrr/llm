use super::*;

#[test]
fn undoes_one_request_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name| dir.path().join(name);
    let read = |name| fs::read_to_string(path(name)).unwrap();
    let mut files = Files::default();
    fs::write(path("a"), "a0").unwrap();
    fs::write(path("b"), "b0").unwrap();

    files.begin_request();
    files.write(&path("a"), b"a1").unwrap();
    files.write(&path("a"), b"a2").unwrap();
    files.write(&path("new/c"), b"c1").unwrap();
    files.write(&path("new/c"), b"c2").unwrap();
    files.begin_request(); // Made no edits, so it is not a step.
    files.begin_request();
    files.write(&path("a"), b"a3").unwrap();
    files.write(&path("b"), b"b1").unwrap();
    fs::write(path("b"), "mine").unwrap();
    files.begin_request();

    let undone = files.undo().unwrap().unwrap();
    assert_eq!(undone.restored, [path("a")]);
    assert_eq!(undone.skipped, [path("b")]);
    assert_eq!((read("a"), read("b")), ("a2".into(), "mine".into()));

    let undone = files.undo().unwrap().unwrap();
    assert_eq!(undone.restored, [path("a")]);
    assert_eq!(undone.removed, [path("new/c")]);
    assert_eq!(read("a"), "a0");
    assert!(!path("new/c").exists());
    assert_eq!(files.undo().unwrap(), None);
}

#[test]
fn never_restores_past_someone_elses_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    let mut files = Files::default();
    files.write(&path, b"one").unwrap();
    files.write(&path, b"two").unwrap();
    // The user puts back an earlier version, which an older edit also produced.
    fs::write(&path, "one").unwrap();
    assert_eq!(
        files.undo().unwrap().unwrap().skipped,
        std::slice::from_ref(&path)
    );
    assert_eq!(fs::read(&path).unwrap(), b"one");

    // A file the user deleted stays deleted.
    files.write(&path, b"three").unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(
        files.undo().unwrap().unwrap().skipped,
        std::slice::from_ref(&path)
    );
    assert!(!path.exists());
}
