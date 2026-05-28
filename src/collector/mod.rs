pub mod gh;

pub use gh::{
    spawn_worker, CollectorConfig, GhCollector, GhHandle, GhState, RepoScope, TickScope,
};
