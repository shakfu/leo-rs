//! Rhai scripts in leo-rs, as a leoapp plugin.
//!
//! `:script NAME [ARGS]` runs the script `NAME` against the open outline.
//! A file `NAME.rhai` in `~/.config/leo-rs/scripts/` overrides the bundled
//! script of that name. `:script` alone lists them.
//!
//! A script reads and edits the outline through the MCP tools
//! (`App::mcp_tool_as`), so it has the same semantics and gnx handles as an
//! MCP client. It gets no file, process or module access. A run is one undo
//! step; a run that fails leaves the outline as it was.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use leoapp::app::{Access, App, Mode};
use leoapp::commands::Command as AppCommand;
use leoapp::plugins::AppPlugin;
use leolib::Document;
use rhai::{Array, Dynamic, Engine, EvalAltResult, Scope};
use serde_json::{json, Value};

/// The plugin.
pub struct ScriptingPlugin;

impl AppPlugin for ScriptingPlugin {
    fn name(&self) -> &'static str {
        "scripting"
    }
    fn commands(&self) -> &'static [AppCommand] {
        &COMMANDS
    }
    fn with_argument(&self, name: &str) -> Option<fn(&mut App, &str)> {
        match name {
            "script" => Some(script),
            _ => None,
        }
    }
}

static COMMANDS: [AppCommand; 1] = [AppCommand {
    name: "script",
    summary: "run a Rhai script against the outline: :script NAME [ARGS]; alone, list them",
    run: |app, _| list(app),
}];

/// The scripts compiled into the plugin, by name.
pub static BUNDLED: &[(&str, &str)] = &[
    (
        "number-headlines",
        include_str!("../scripts/number-headlines.rhai"),
    ),
    (
        "strip-trailing-whitespace",
        include_str!("../scripts/strip-trailing-whitespace.rhai"),
    ),
    ("toc", include_str!("../scripts/toc.rhai")),
    ("word-count", include_str!("../scripts/word-count.rhai")),
];

/// Limits on a run. A script runs on the UI thread, so a loop that never
/// ends must be stopped by the engine.
const MAX_OPERATIONS: u64 = 10_000_000;
const MAX_CALL_LEVELS: usize = 128;
const MAX_STRING_SIZE: usize = 16 << 20;
const MAX_ARRAY_SIZE: usize = 1 << 20;
const MAX_MAP_SIZE: usize = 1 << 16;

/// What a script may do through the tools: edit, never save.
const ACCESS: Access = Access {
    edit: true,
    save: false,
    within: None,
};

#[derive(Default)]
struct State {
    /// Read user scripts from here in place of `~/.config/leo-rs/scripts`.
    dir: Option<PathBuf>,
}

/// Read user scripts from `dir`, as a test does.
pub fn set_dir(app: &mut App, dir: PathBuf) {
    app.plugin_data::<State>().dir = Some(dir);
}

fn user_dir(app: &mut App) -> Option<PathBuf> {
    match &app.plugin_data::<State>().dir {
        Some(dir) => Some(dir.clone()),
        None => leoapp::config::dir().map(|d| d.join("scripts")),
    }
}

/// A script name is a file name with no directory in it, so `:script ../x`
/// cannot reach outside the scripts directory.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The script's source, and whether it is the user's.
fn source(app: &mut App, name: &str) -> Result<(String, bool), String> {
    if !valid_name(name) {
        return Err(format!(
            "script: {name} is not a script name: letters, digits, - and _"
        ));
    }
    if let Some(dir) = user_dir(app) {
        let path = dir.join(format!("{name}.rhai"));
        match std::fs::read_to_string(&path) {
            Ok(text) => return Ok((text, true)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("script: {}: {e}", path.display())),
        }
    }
    BUNDLED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, text)| (text.to_string(), false))
        .ok_or_else(|| format!("script: no script {name}; :script lists them"))
}

/// `:script`: every script, the user's marked, in the help overlay.
fn list(app: &mut App) {
    let mut names: Vec<(String, &str)> = BUNDLED
        .iter()
        .map(|(n, _)| (n.to_string(), "bundled"))
        .collect();
    if let Some(dir) = user_dir(app) {
        let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        for entry in entries {
            let path = entry.path();
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if path.extension().is_none_or(|e| e != "rhai") || !valid_name(name) {
                continue;
            }
            match names.iter_mut().find(|(n, _)| n == name) {
                Some(entry) => entry.1 = "yours, over the bundled one",
                None => names.push((name.to_string(), "yours")),
            }
        }
    }
    names.sort();
    let width = names.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    let lines = names
        .iter()
        .map(|(n, from)| format!("{n:width$}  {from}"))
        .collect();
    app.overlay = Some(("scripts".to_string(), lines));
    app.help_scroll = 0;
    app.mode = Mode::Help;
}

/// `:script NAME [ARGS]`.
fn script(app: &mut App, arg: &str) {
    let mut words = arg.split_whitespace();
    let Some(name) = words.next() else {
        return list(app);
    };
    let args: Vec<String> = words.map(str::to_string).collect();
    match source(app, name) {
        Ok((text, _)) => run(app, name, &text, args),
        Err(e) => app.message = e,
    }
}

/// Run `text` as the script `name`, as one undo step.
pub fn run(app: &mut App, name: &str, text: &str, args: Vec<String>) {
    // Registered functions must be `'static`, so they cannot hold `&mut App`.
    // The app moves into a cell for the run, and back after it.
    let shared = Rc::new(RefCell::new(std::mem::replace(
        app,
        App::new(Document::new_empty("")),
    )));
    let said = Rc::new(RefCell::new(Said::default()));
    let log = shared.borrow().messages.clone();
    let before = {
        let mut app = shared.borrow_mut();
        app.message.clear();
        app.doc.begin_group(&format!("script {name}"));
        app.doc.undoer().version()
    };
    let result = {
        let engine = engine(&shared, &said);
        let mut scope = Scope::new();
        let args: Array = args.into_iter().map(Dynamic::from).collect();
        scope.push_constant("ARGS", args);
        engine.run_with_scope(&mut scope, text)
    };
    let inner = Rc::try_unwrap(shared)
        .ok()
        .expect("the engine, and every clone, is dropped")
        .into_inner();
    *app = inner;
    app.doc.end_group();
    let edited = app.doc.undoer().version() != before;
    // The tools log each edit; the run is logged once, below.
    app.messages = log;
    let said = std::mem::take(&mut *said.borrow_mut());
    for line in &said.printed {
        app.log(line.clone());
    }
    match result {
        Err(e) => {
            if edited {
                app.run("undo", 1);
            }
            app.message = format!("script {name}: {}", error_text(&e));
        }
        Ok(()) => {
            app.check_rules(true);
            if !app.message.starts_with("refused: ") {
                app.message = match (said.message, said.printed.len()) {
                    (Some(m), _) => m,
                    (None, 0) => format!("ran {name}"),
                    (None, _) => said.printed.last().cloned().unwrap_or_default(),
                };
            }
        }
    }
    let lines = app.body_buffer();
    app.editor.clamp(&lines);
    app.log_message();
}

/// What a script said: `print` lines, and the last `message`.
#[derive(Default)]
struct Said {
    printed: Vec<String>,
    message: Option<String>,
}

fn error_text(e: &EvalAltResult) -> String {
    match e {
        // `throw "text"` is the script's own message, without Rhai's wrapping.
        EvalAltResult::ErrorRuntime(value, pos) if value.is_string() => {
            format!("{value} ({pos})")
        }
        e => e.to_string(),
    }
}

type Shared = Rc<RefCell<App>>;
type Fallible<T> = Result<T, Box<EvalAltResult>>;

/// Run one MCP tool for the script.
fn tool(app: &Shared, name: &str, args: Value) -> Fallible<Value> {
    let result = app.borrow_mut().mcp_tool_as(ACCESS, name, &args);
    result.map_err(|e| format!("{name}: {e}").into())
}

fn field(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_string()
}

fn engine(app: &Shared, said: &Rc<RefCell<Said>>) -> Engine {
    let mut engine = Engine::new();
    engine
        .set_max_operations(MAX_OPERATIONS)
        .set_max_call_levels(MAX_CALL_LEVELS)
        .set_max_string_size(MAX_STRING_SIZE)
        .set_max_array_size(MAX_ARRAY_SIZE)
        .set_max_map_size(MAX_MAP_SIZE)
        // `import` would read files; a script is one file.
        .set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());

    let s = said.clone();
    engine.on_print(move |text| s.borrow_mut().printed.push(text.to_string()));
    let s = said.clone();
    engine.on_debug(move |text, _, pos| s.borrow_mut().printed.push(format!("{text} ({pos})")));
    let s = said.clone();
    engine.register_fn("message", move |text: &str| {
        s.borrow_mut().message = Some(text.to_string());
    });

    let a = app.clone();
    engine.register_fn("current", move || -> Fallible<String> {
        let value = tool(&a, "selection", json!({}))?;
        Ok(field(&value, "gnx"))
    });
    let a = app.clone();
    engine.register_fn("node", move |gnx: &str| -> Fallible<Dynamic> {
        let value = tool(&a, "read_node", json!({ "gnx": gnx }))?;
        rhai::serde::to_dynamic(value)
    });
    let a = app.clone();
    engine.register_fn("headline", move |gnx: &str| -> Fallible<String> {
        let value = tool(&a, "read_node", json!({ "gnx": gnx }))?;
        Ok(field(&value, "headline"))
    });
    let a = app.clone();
    engine.register_fn("body", move |gnx: &str| -> Fallible<String> {
        let value = tool(&a, "read_node", json!({ "gnx": gnx }))?;
        Ok(field(&value, "body"))
    });
    let a = app.clone();
    engine.register_fn("children", move |gnx: &str| -> Fallible<Array> {
        let value = tool(&a, "read_node", json!({ "gnx": gnx }))?;
        let children = value["children"].as_array().cloned().unwrap_or_default();
        Ok(children
            .iter()
            .map(|c| Dynamic::from(field(c, "gnx")))
            .collect())
    });
    let a = app.clone();
    engine.register_fn("subtree", move |gnx: &str| -> Fallible<Array> {
        // The tools have no subtree walk; a script's recursion over
        // `children` would cost a call per node.
        let app = a.borrow();
        let o = app.outline();
        let top = o
            .all_unique_positions()
            .into_iter()
            .find(|p| p.gnx(o) == gnx)
            .ok_or_else(|| format!("subtree: no node with gnx {gnx}"))?;
        let mut seen = std::collections::HashSet::new();
        Ok(top
            .self_and_subtree(o)
            .into_iter()
            .filter(|p| seen.insert(p.v))
            .map(|p| Dynamic::from(p.gnx(o).to_string()))
            .collect())
    });
    let a = app.clone();
    engine.register_fn("search", move |pattern: &str| -> Fallible<Dynamic> {
        let value = tool(
            &a,
            "search",
            json!({ "pattern": pattern, "limit": 100_000 }),
        )?;
        rhai::serde::to_dynamic(&value["matches"])
    });
    let a = app.clone();
    engine.register_fn(
        "set_headline",
        move |gnx: &str, text: &str| -> Fallible<()> {
            tool(&a, "set_headline", json!({ "gnx": gnx, "headline": text })).map(drop)
        },
    );
    let a = app.clone();
    engine.register_fn("set_body", move |gnx: &str, text: &str| -> Fallible<()> {
        tool(&a, "set_body", json!({ "gnx": gnx, "body": text })).map(drop)
    });
    let a = app.clone();
    let insert = move |gnx: &str, place: &str, headline: &str, body: &str| -> Fallible<String> {
        let args = json!({ "gnx": gnx, "place": place, "headline": headline, "body": body });
        let value = tool(&a, "insert_node", args)?;
        Ok(field(&value, "gnx"))
    };
    let insert2 = insert.clone();
    engine.register_fn("insert_node", insert);
    engine.register_fn(
        "insert_node",
        move |gnx: &str, place: &str, headline: &str| insert2(gnx, place, headline, ""),
    );
    let a = app.clone();
    engine.register_fn("delete_node", move |gnx: &str| -> Fallible<()> {
        tool(&a, "delete_node", json!({ "gnx": gnx })).map(drop)
    });
    let a = app.clone();
    engine.register_fn(
        "move_node",
        move |gnx: &str, target: &str, place: &str| -> Fallible<()> {
            let args = json!({ "gnx": gnx, "target": target, "place": place });
            tool(&a, "move_node", args).map(drop)
        },
    );
    let a = app.clone();
    engine.register_fn("select", move |gnx: &str| -> Fallible<()> {
        tool(&a, "select_node", json!({ "gnx": gnx })).map(drop)
    });
    engine
}
