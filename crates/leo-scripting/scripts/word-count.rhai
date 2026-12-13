// Count the lines and words in the selected node and its subtree.
// It changes nothing.
let nodes = 0;
let lines = 0;
let words = 0;
for gnx in subtree(current()) {
    nodes += 1;
    for line in body(gnx).split("\n") {
        if line.len > 0 {
            lines += 1;
        }
        for word in line.split(" ") {
            if word.len > 0 {
                words += 1;
            }
        }
    }
}
message(`${nodes} nodes, ${lines} lines, ${words} words`);
