//! One module per fuzz target, each exposing a serde-serializable `Input`
//! and `run(input)`. Register new targets in `TARGETS` as well.

pub mod ansi_parser;
pub mod attached_ops;
pub mod claude_code;
pub mod edit_ops;
pub mod engine_events;
pub mod engine_turns;
pub mod grid_invariants;
pub mod html;
pub mod lua_loop;
pub mod mermaid;
pub mod notebook;
pub mod parsers;
pub mod path_rules;
pub mod provider_body;
pub mod provider_stream;
pub mod smelt_loop;
pub mod store_state;
pub mod term_input;
pub mod text_ops;
pub mod transcript_ops;
pub mod transcript_render;
