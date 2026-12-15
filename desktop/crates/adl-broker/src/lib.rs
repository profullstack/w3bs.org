//! Agentic Desktop Layer broker: authorization, leases, input engine, audit and adapters.

pub mod adapter;
pub mod audit;
pub mod broker;
pub mod browser;
pub mod cdp;
pub mod live;
pub mod mock;
pub mod recorder;
pub mod screen_memory;
pub mod store;
pub mod training_bundle;
pub mod ui;
pub mod util;

pub use adapter::{Adapter, InputEvent, PixelRect, SessionEvent, StreamPixels, UiBackend};
pub use broker::{Broker, Config, EnableChallenge, Peer, Principal};
pub use live::{WatchRequest, WatchResult};
pub use recorder::{StartRequest, TrainingConfig};
