//! `:script` in leoapp. Its own test binary, as the plugin list is one per
//! process.

use leo_scripting::ScriptingPlugin;
use leoapp::app::{App, Mode};
use leolib::{Document, Position};

/// `Top` > `b`, `a`; `Other`. `Top` is selected. User scripts come from
/// `dir`.
fn app(dir: &std::path::Path) -> App {
    leoapp::plugins::register(vec![&ScriptingPlugin]);
    let mut doc = Document::new_empty("");
    let root = doc.outline().root_position().unwrap();
    doc.set_headline(&root, "Top");
    doc.set_body(&root, "top  \ntext\t\n");
    let b = doc.outline_mut_untracked().insert_as_last_child(&root);
    doc.set_headline(&b, "b");
    doc.set_body(&b, "one two  \n");
    let a = doc.outline_mut_untracked().insert_as_last_child(&root);
    doc.set_headline(&a, "a");
    let other = doc.outline_mut_untracked().insert_after(&root);
    doc.set_headline(&other, "Other");
    doc.set_body(&other, "untouched  \n");
    doc.clear_undo();
    let mut app = App::new(doc);
    leo_scripting::set_dir(&mut app, dir.to_path_buf());
    app
}

fn find(app: &App, h: &str) -> Position {
    let o = app.outline();
    o.all_positions().into_iter().find(|p| p.h(o) == h).unwrap()
}

fn heads(app: &App) -> Vec<String> {
    let o = app.outline();
    o.all_positions()
        .iter()
        .map(|p| format!("{}{}", "  ".repeat(p.level()), p.h(o)))
        .collect()
}

fn write(dir: &std::path::Path, name: &str, text: &str) {
    std::fs::write(dir.join(format!("{name}.rhai")), text).unwrap();
}

#[test]
fn number_headlines_numbers_and_renumbers_as_one_undo_step() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app(dir.path());
    app.run_command_line("script number-headlines");
    assert_eq!(app.message, "numbered 2 children");
    assert_eq!(heads(&app), ["Top", "  1. b", "  2. a", "Other"]);
    app.run_command_line("script number-headlines");
    assert_eq!(heads(&app), ["Top", "  1. b", "  2. a", "Other"]);
    app.run_command_line("undo");
    app.run_command_line("undo");
    assert_eq!(heads(&app), ["Top", "  b", "  a", "Other"]);
}

#[test]
fn strip_trailing_whitespace_keeps_to_the_subtree() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app(dir.path());
    app.run_command_line("script strip-trailing-whitespace");
    assert_eq!(app.message, "stripped trailing blanks in 2 nodes");
    let o = app.outline();
    assert_eq!(find(&app, "Top").b(o), "top\ntext\n");
    assert_eq!(find(&app, "b").b(o), "one two\n");
    assert_eq!(find(&app, "Other").b(o), "untouched  \n");
}

#[test]
fn toc_inserts_a_contents_node() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app(dir.path());
    app.run_command_line("script toc");
    assert_eq!(heads(&app), ["Top", "  Contents", "  b", "  a", "Other"]);
    assert_eq!(find(&app, "Contents").b(app.outline()), "- b\n- a\n");
    app.select(find(&app, "Other"));
    app.run_command_line("script toc");
    assert_eq!(
        app.message,
        "script toc: the selected node has no children (line 25, position 5)"
    );
}

#[test]
fn word_count_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app(dir.path());
    app.run_command_line("script word-count");
    assert_eq!(app.message, "3 nodes, 3 lines, 4 words");
    assert!(!app.doc.undoer().can_undo());
}

#[test]
fn a_users_script_overrides_the_bundled_one_and_gets_its_arguments() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "toc", r#"message(`mine: ${ARGS}`);"#);
    write(dir.path(), "hello", r#"print("one"); print("two");"#);
    let mut app = app(dir.path());
    app.run_command_line("script toc a b");
    assert_eq!(app.message, r#"mine: ["a", "b"]"#);
    app.run_command_line("script hello");
    assert_eq!(app.message, "two");
    assert!(app
        .messages
        .ends_with(&["one".into(), "two".into(), "two".into()]));
    app.run_command_line("script");
    assert_eq!(app.mode, Mode::Help);
    let (title, lines) = app.overlay.clone().unwrap();
    assert_eq!(title, "scripts");
    assert!(lines
        .iter()
        .any(|l| l.starts_with("hello") && l.ends_with("yours")));
    assert!(lines
        .iter()
        .any(|l| l.starts_with("toc") && l.ends_with("over the bundled one")));
}

#[test]
fn a_failed_run_leaves_the_outline_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "half",
        r#"set_headline(current(), "changed"); set_body("no-such-gnx", "x");"#,
    );
    let mut app = app(dir.path());
    app.run_command_line("script half");
    assert!(
        app.message.starts_with("script half: ") && app.message.contains("no node with gnx"),
        "{}",
        app.message
    );
    assert_eq!(heads(&app), ["Top", "  b", "  a", "Other"]);
    assert!(!app.doc.undoer().can_undo());
}

#[test]
fn a_loop_that_never_ends_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "spin", "loop {}");
    let mut app = app(dir.path());
    app.run_command_line("script spin");
    assert!(
        app.message.contains("Too many operations"),
        "{}",
        app.message
    );
}

#[test]
fn a_script_cannot_reach_files_or_other_scripts() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "imp", r#"import "word-count" as w;"#);
    let mut app = app(dir.path());
    app.run_command_line("script imp");
    assert!(app.message.contains("not found"), "{}", app.message);
    app.run_command_line("script ../imp");
    assert!(app.message.contains("not a script name"), "{}", app.message);
    app.run_command_line("script nothing");
    assert_eq!(app.message, "script: no script nothing; :script lists them");
}
