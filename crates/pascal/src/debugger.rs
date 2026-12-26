//! Debugging programs of Free Pascal: the debug adapter, the locator which turns tasks into debug
//! sessions, and the scripts which teach GDB and LLDB the types of Pascal.
//!
//! The tests of the scripts are in `test_data/debugger`.

mod adapter;
mod configuration;
mod gdb;
mod locator;
mod program;
mod scripts;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use dap::DapRegistry;
use gpui::App;

pub use adapter::PascalDebugAdapter;
pub use locator::PascalLocator;

use adapter::PascalAwareAdapter;
use configuration::Engine;

/// Has to be called after the initialization of the common adapters, which it extends.
pub fn init_debugger(cx: &mut App) {
    let registry = DapRegistry::global(cx).clone();
    let code_lldb = registry.adapter("CodeLLDB");
    let pascal = Arc::new(PascalDebugAdapter {
        code_lldb: code_lldb.clone(),
    });
    registry.add_adapter(pascal.clone());
    registry.add_locator(Arc::new(PascalLocator));
    for (stock, engine) in [
        (registry.adapter("GDB"), Engine::Gdb),
        (code_lldb, Engine::Lldb),
    ] {
        if let Some(stock) = stock {
            registry.add_adapter(Arc::new(PascalAwareAdapter {
                stock,
                pascal: pascal.clone(),
                engine,
            }));
        }
    }
}
