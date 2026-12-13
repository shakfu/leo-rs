// Number the selected node's children: "1. ", "2. ", ...
// A number an earlier run added is replaced, so running it again renumbers.
let n = 0;
for child in children(current()) {
    n += 1;
    let h = headline(child);
    let at = 0;
    while at < h.len && "0123456789".contains(h[at]) {
        at += 1;
    }
    if at > 0 && h.sub_string(at, 2) == ". " {
        h = h.sub_string(at + 2);
    }
    set_headline(child, `${n}. ${h}`);
}
message(`numbered ${n} children`);
