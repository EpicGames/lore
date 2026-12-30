// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The environment variables that locate a caller's configuration and credentials, how the value of
//! a variable that turns something on or off is read, and the one test point a variable arms.
//!
//! A call relayed to the Lore service carries its caller's values of the variables that locate
//! its configuration and credentials, and reads them in place of the service's own, so that it
//! finds the configuration and credentials it would have found in the caller's process.

use std::any::Any;
use std::sync::OnceLock;

use crate::runtime::LORE_CONTEXT;
use crate::wire_schema::WireSchema;
use crate::wire_schema::schema_text;

/// Directory holding the global configuration and data, in place of the per-user default.
pub const GLOBAL_PATH_VAR: &str = "LORE_GLOBAL_PATH";

/// Directory holding the token store, in place of the per-user default.
pub const AUTH_PATH_VAR: &str = "LORE_AUTH_PATH";

/// Where the token store keeps its encryption key, as an [`AuthStore`] value.
pub const AUTH_STORE_VAR: &str = "LORE_AUTH_STORE";

/// Where the token store keeps its encryption key, as `LORE_AUTH_STORE` and the global
/// configuration's `[auth] store` name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthStore {
    /// The operating system's secure store.
    Secure,
    /// A file beside the token store, readable by its owner alone.
    Fallback,
}

impl AuthStore {
    /// The value of `LORE_AUTH_STORE` that selects this store.
    pub const fn as_var(self) -> &'static str {
        match self {
            Self::Secure => "secure",
            Self::Fallback => "fallback",
        }
    }

    /// The store a value of `LORE_AUTH_STORE` names, or `None` for a value that names neither.
    pub fn from_var(value: &str) -> Option<Self> {
        [Self::Secure, Self::Fallback]
            .into_iter()
            .find(|store| store.as_var() == value)
    }
}

/// The variables a call carries.
#[lore_macro::test_pub]
const CALL_VARIABLES: [&str; 3] = [GLOBAL_PATH_VAR, AUTH_PATH_VAR, AUTH_STORE_VAR];

/// A process's values of the variables a call carries, unset ones included, so that a variable
/// its caller left unset is not read from the service's environment either.
#[lore_macro::test_pub]
#[derive(Clone, Debug, Default, PartialEq, bitcode::Encode, bitcode::Decode)]
pub struct CallEnvironment {
    values: [Option<String>; CALL_VARIABLES.len()],
}

/// The schema of the values with the names of the variables they hold, in order: which value is
/// which is decided by [`CALL_VARIABLES`], which the values' type doesn't carry.
impl WireSchema for CallEnvironment {
    const SCHEMA: u64 = call_environment_schema(&CALL_VARIABLES);
}

/// The schema of a [`CallEnvironment`] that carries the variables `names` names, in order.
#[lore_macro::test_pub]
const fn call_environment_schema(names: &[&str]) -> u64 {
    let mut hash = <[Option<String>; CALL_VARIABLES.len()] as WireSchema>::SCHEMA;
    let mut index = 0;
    while index < names.len() {
        hash = schema_text(hash, names[index]);
        index += 1;
    }
    hash
}

impl CallEnvironment {
    /// This process's values.
    pub fn capture() -> Self {
        Self {
            values: CALL_VARIABLES.map(|name| std::env::var(name).ok()),
        }
    }

    /// The value carried for `name`, or `None` for a variable a call does not carry.
    fn get(&self, name: &str) -> Option<&Option<String>> {
        let index = CALL_VARIABLES
            .iter()
            .position(|variable| *variable == name)?;
        Some(&self.values[index])
    }
}

/// Finds the environment a [`LORE_CONTEXT`] value carries.
pub type ContextEnvironment =
    for<'a> fn(&'a (dyn Any + Send + Sync)) -> Option<&'a CallEnvironment>;

static CONTEXT_ENVIRONMENT: OnceLock<ContextEnvironment> = OnceLock::new();

/// Sets how [`var`] finds the environment a [`LORE_CONTEXT`] value carries, for the crate that
/// defines the value: this crate propagates the context without knowing its type.
pub fn find_context_environment_with(find: ContextEnvironment) {
    CONTEXT_ENVIRONMENT.get_or_init(|| find);
}

/// The value of `name` for the call this task runs: the one the call carries, and this process's
/// for a variable it does not carry or outside any call.
pub fn var(name: &str) -> Option<String> {
    let carried = CONTEXT_ENVIRONMENT.get().and_then(|find| {
        LORE_CONTEXT
            .try_with(|context| find(context.as_ref())?.get(name).cloned())
            .ok()
            .flatten()
    });
    carried.unwrap_or_else(|| std::env::var(name).ok())
}

/// Whether the value of a variable that turns something on or off turns it off: `0`, `false`, `no`
/// or `off`, in upper or lower case and with surrounding white space.
pub fn reads_as_off(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Whether a test lets this process keep the external root on a tmpfs, with
/// [`crate::test_util::EXTERNAL_ROOT_ON_TMPFS_VAR`]. It reads the environment at each call, so only
/// a check that is about to refuse a tmpfs calls it.
///
/// It is here, behind this crate's `test-util`, because that feature is what marks a binary as
/// built with test hooks ([`crate::version`]), and a build can turn it on without that of the
/// crates above.
#[cfg(feature = "test-util")]
pub fn external_root_on_tmpfs() -> bool {
    crate::test_util::is_set(crate::test_util::EXTERNAL_ROOT_ON_TMPFS_VAR)
}

/// Always `false`: a build without `test-util` has no test point to arm.
#[cfg(not(feature = "test-util"))]
#[inline]
pub const fn external_root_on_tmpfs() -> bool {
    false
}
