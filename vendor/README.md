# vt100

`vt100/` is vt100 0.16.2 from crates.io, under its original MIT license.
The local changes expose stable row coordinates, retained history cells, and a
selection generation that changes on resize, reset, and screen switches.
These let terminal selections follow output and scrollback, including when the
history buffer is full, without guessing movement from repeated text.

The changes are in `src/grid.rs` and `src/screen.rs`. Keep these APIs when
updating the vendored crate.
