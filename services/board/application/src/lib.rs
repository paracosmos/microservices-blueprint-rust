//! board application layer: use cases and ports.
//!
//! Ports are traits with `async fn`. Adapters implement them and `app`
//! injects them as generic parameters. `Arc<dyn Port>` does not work for
//! traits with `async fn`, because such traits are not dyn-compatible.
