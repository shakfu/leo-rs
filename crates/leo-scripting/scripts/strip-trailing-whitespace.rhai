// Strip blanks at the ends of lines in the selected node and its subtree.
let changed = 0;
for gnx in subtree(current()) {
    let old = body(gnx);
    let out = "";
    let first = true;
    for line in old.split("\n") {
        // Rhai's strings have `trim`, but no `trim_end`.
        while line.ends_with(" ") || line.ends_with("\t") {
            line.pop();
        }
        if !first {
            out += "\n";
        }
        out += line;
        first = false;
    }
    if out != old {
        set_body(gnx, out);
        changed += 1;
    }
}
message(`stripped trailing blanks in ${changed} nodes`);
