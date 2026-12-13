# leo-scripting

[Rhai](https://rhai.rs) scripts for [leo-rs](https://github.com/shakfu/leo-rs), as a leoapp plugin. `:script NAME [ARGS]` runs a script against the open outline, as one undo step. Scripts ship with the crate, and a file of the same name in `~/.config/leo-rs/scripts/` overrides one.

leotui and leogui register it through `leo-plugins` when built with its `scripting` feature. What it does: [docs/plugins.md](https://github.com/shakfu/leo-rs/blob/main/docs/plugins.md).

License: MIT.
