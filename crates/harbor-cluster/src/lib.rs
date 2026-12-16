//! Runs harbor-consensus validators against real (or fake) reth nodes.
pub mod app;
pub mod codec;
pub mod runtime;
pub mod walstore;

#[cfg(test)]
mod fake;
