mod command;
mod inspect;
mod openssl;
mod runner;

#[cfg(test)]
pub mod fake;

pub use command::CommandSpec;
pub use inspect::{
    is_exact, require_process_tools, start_signature, ProcessInspector, RealProcessInspector,
};
pub(crate) use openssl::require_openssl;
pub use runner::{LoggedChild, ProcessRunner, RealProcessRunner};
