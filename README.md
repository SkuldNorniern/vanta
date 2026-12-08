# vanta

terminal core in rust: a pty and a vt parser with its grid. no ui in here.
used by Glacia and Ligase.

- pty: ConPTY on windows, openpty and fork on unix. resize, kill, exit status
- vt: xterm style parser, scrollback ring, rewrap on resize, alt screen
- wide chars and clusters: hangul, cjk, emoji, flags, zwj, combining marks
- sgr colours (16, 256, truecolour), underline styles, osc 8 links
- mouse modes, bracketed paste, focus events, synchronized output (2026)
- osc 7 cwd, osc 52 clipboard, palette queries, bell and title events
- scrollback search on its own thread

```rust
use vanta::Terminal;

let term = Terminal::spawn_with_size(80, 24)?;
term.write_str("echo hi\r")?;
let frame = term.snapshot();
println!("{}", frame.text_snapshot());
# Ok::<(), std::io::Error>(())
```

`Vt` works alone too: feed it bytes, read the cells.

## license

Apache-2.0
