//! Compare runs: a mirrored split recorded as a regression test. Every step
//! the leading pane takes is logged; after each, every pane settles and is
//! snapshotted (URL, title, visible controls, API calls, console errors,
//! masked screenshot), and the panes are checked against each other and
//! against a baseline run, with a spec saying which differences are expected.
//! Runs are written to `~/.tinker/runs/<id>/` (store.rs).

pub mod checks;
pub mod machine;
pub mod model;
pub mod normalize;
pub mod pixels;
pub mod report;
pub mod spec;
pub mod store;
mod engine;

pub(crate) use engine::CompareState;
