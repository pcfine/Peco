pub mod agent;
pub mod echo;
pub mod hub;
// 模块按职责命名，契约文件就叫 machine.rs；重名只是路径重复，不表示分层。
#[allow(clippy::module_inception)]
pub mod machine;
pub mod model;
pub mod runtime;
pub mod sink;
pub mod state;
pub mod store;

pub use crate::machine::machine::{Machine, MachineDescriptor, MachineError};
pub use agent::{AgentMachine, AgentMachineConfig, MAX_ARTIFACTS_PER_TASK, artifact_from_decl};
pub use echo::EchoMachine;
pub use hub::{HubConfig, ObsStream, TaskHub};
pub use model::{
    Artifact, ArtifactId, OutputView, Progress, TaggedJson, Task, TaskContext, TaskError,
    TaskFilter, TaskId, TaskOutcome, TaskSnapshot, TaskSource,
};
pub use runtime::{CONVERSATION_KIND_PREFIX, MachineRuntime, validate_agent_name};
pub use sink::{SinkError, TaskSink};
pub use state::{ObsEvent, OutputChunk, TaskState, Update, UpdateBody, UpdateOrigin};
pub use store::{InMemoryStore, StoreError, TaskStore};
