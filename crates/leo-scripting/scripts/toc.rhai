// Insert a "Contents" node as the selected node's first child, listing
// its subtree's headlines, indented by depth. `:script toc N` stops at
// depth N.
let limit = if ARGS.len > 0 { parse_int(ARGS[0]) } else { 1000 };
let top = current();

fn lines_of(gnx, depth, limit) {
    let out = [];
    if depth > limit {
        return out;
    }
    let indent = "";
    for i in 1..depth {
        indent += "  ";
    }
    for child in children(gnx) {
        out.push(`${indent}- ${headline(child)}`);
        out += lines_of(child, depth + 1, limit);
    }
    out
}

let lines = lines_of(top, 1, limit);
if lines.is_empty() {
    throw "the selected node has no children";
}
let text = "";
for line in lines {
    text += line + "\n";
}
insert_node(children(top)[0], "before", "Contents", text);
message(`contents: ${lines.len} headlines`);
