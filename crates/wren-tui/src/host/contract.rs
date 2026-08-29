use anyhow::Result;

/// Host behavior stays in this contract. `App` is the implementation.
/// Product features should call these hooks rather than adding shared-root
/// match arms.
pub trait Host {
    fn set_message(&mut self, message: impl Into<String>) -> Result<()>;
    fn show_error(&mut self, error: impl std::fmt::Display);
    fn execute_ex(&mut self, input: &str) -> Result<()>;
    fn save_active(&mut self) -> Result<()>;
}
