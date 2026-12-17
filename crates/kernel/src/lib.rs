//! `sensei-kernel` — the shared vocabulary of the sensei gateway: config, IO,
//! cost, trace, and error types, the capability traits, and the adapter
//! registry. This crate depends on nothing else in the workspace; every other
//! gateway crate depends on it.

pub mod adapters;
pub mod readiness;
pub mod registry;
pub mod types;

pub use adapters::capability::{
    ChatModel, DecisionModel, EmbedModel, ImageModel, Model, RerankModel, SttModel, TtsModel,
    VideoModel,
};
pub use adapters::{AdapterRegistry, RegisterInto};
pub use readiness::{ProvisionEvent, ProvisionPhase, ReadinessProbe};
pub use registry::{ModelEntry, ModelFormat, ModelResolver, ModelSource, ResolveError};
pub use types::capability::Capability;
pub use types::credential::{CredentialPolicy, CredentialSource, OAUTH_PREFIX, oauth_token};
pub use types::error::GatewayError;
pub use types::request::{InferenceRequest, InferenceResponse};
