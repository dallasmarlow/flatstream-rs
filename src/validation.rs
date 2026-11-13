//! Validation strategies for payload safety.
//!
//! This module defines the `Validator` trait and core implementations that can be
//! composed with any `Framer`/`Deframer` via adapters. It mirrors the checksum
//! strategy pattern to preserve orthogonality and zero-cost opt-out.
//!
//! Scope: stateless inspection of already-deframed payload slices (`&[u8]`);
//! wire-header length bounds and checksums live in [`framing`](crate::framing).

use crate::error::{Error, Result};
use std::fmt;

/// A trait for message validation strategies.
///
/// Implementations validate a deframed payload (after any checksum verification)
/// to ensure safety before the application accesses it. Validators must be
/// thread-safe (`Send + Sync`) to compose cleanly across adapters and readers.
pub trait Validator: Send + Sync {
    /// Validates the payload according to the implementation's rules.
    ///
    /// Returns `Ok(())` if valid, or `ErrorKind::ValidationFailed` on failure.
    fn validate(&self, payload: &[u8]) -> Result<()>;

    /// Returns the name of this validator for diagnostics/monitoring.
    fn name(&self) -> &'static str;
}

/// A no-op validator for maximum performance.
///
/// Serves as the zero-cost abstraction path: when used, the compiler can inline
/// and eliminate the call entirely.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoValidator;

impl Validator for NoValidator {
    #[inline(always)]
    fn validate(&self, _payload: &[u8]) -> Result<()> {
        Ok(())
    }

    fn name(&self) -> &'static str {
        "NoValidator"
    }
}

/// Table-root structural validation for FlatBuffer integrity.
///
/// Uses the `flatbuffers` verifier to ensure the buffer describes a
/// structurally valid FlatBuffer table root without schema knowledge.
///
/// Limitations:
/// - Validates only table-root buffers. It checks that the buffer has a valid
///   table/vtable layout and respects DoS-limiting options (depth, table count),
///   but it does not perform schema-specific field verification.
/// - For non-table roots (e.g., struct/vector) or when you need type certainty,
///   use `TypedValidator` with your generated verifier.
#[derive(Clone, Copy, Debug)]
pub struct TableRootValidator {
    max_depth: usize,
    max_tables: usize,
}

impl TableRootValidator {
    /// Default nested-table recursion ceiling (`64`), matching
    /// `flatbuffers::VerifierOptions::default()` to bound stack and verifier work
    /// on deeply nested or adversarial tables.
    pub const DEFAULT_MAX_DEPTH: usize = 64;

    /// Default per-buffer visited-table ceiling (`1_000_000`), matching
    /// `flatbuffers::VerifierOptions::default()` to prevent DAG-sharing
    /// amplification attacks while permitting large legitimate payloads.
    pub const DEFAULT_MAX_TABLES: usize = 1_000_000;

    /// Creates a new `TableRootValidator` with [`DEFAULT_MAX_DEPTH`](Self::DEFAULT_MAX_DEPTH)
    /// and [`DEFAULT_MAX_TABLES`](Self::DEFAULT_MAX_TABLES).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_depth: Self::DEFAULT_MAX_DEPTH,
            max_tables: Self::DEFAULT_MAX_TABLES,
        }
    }

    /// Creates a validator with explicit verification limits.
    #[must_use]
    pub const fn with_limits(max_depth: usize, max_tables: usize) -> Self {
        Self {
            max_depth,
            max_tables,
        }
    }
}

impl Default for TableRootValidator {
    fn default() -> Self {
        Self::new()
    }
}

impl Validator for TableRootValidator {
    #[inline]
    fn validate(&self, payload: &[u8]) -> Result<()> {
        // Bounds guard: a valid FlatBuffer begins with a 4-byte root offset,
        // and the slice index below reads `payload[0..4]` directly.
        if payload.len() < 4 {
            return Err(Error::validation_failed(
                self.name(),
                "buffer too small for FlatBuffer",
            ));
        }

        let opts = flatbuffers::VerifierOptions {
            max_depth: self.max_depth,
            max_tables: self.max_tables,
            ..Default::default()
        };

        let mut verifier = flatbuffers::Verifier::new(&opts, payload);

        // `root_rel` is read directly from untrusted bytes and may exceed `payload.len()`;
        // `Verifier::visit_table` checks alignment, bounds, and the vtable soffset before
        // dereferencing, and `.finish()` pops the verifier's depth accounting.
        let root_rel =
            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;

        verifier
            .visit_table(root_rel)
            .map(|tv| tv.finish())
            .map_err(|e| Error::validation_failed(self.name(), e.to_string()))?;

        Ok(())
    }

    fn name(&self) -> &'static str {
        "TableRootValidator"
    }
}

/// Size-based validator for quick sanity checks.
#[derive(Clone, Copy, Debug)]
pub struct SizeValidator {
    min_size: usize,
    max_size: usize,
}

impl SizeValidator {
    /// Creates a validator accepting payloads whose byte length lies in `min_size..=max_size`.
    ///
    /// If `min_size > max_size`, the range is empty and every payload is rejected.
    #[must_use]
    pub const fn new(min_size: usize, max_size: usize) -> Self {
        Self { min_size, max_size }
    }
}

impl Validator for SizeValidator {
    #[inline(always)]
    fn validate(&self, payload: &[u8]) -> Result<()> {
        let size = payload.len();
        if size < self.min_size {
            return Err(Error::validation_failed(
                self.name(),
                format!("payload size {size} is less than min {}", self.min_size),
            ));
        }
        if size > self.max_size {
            return Err(Error::validation_failed(
                self.name(),
                format!("payload size {size} exceeds max {}", self.max_size),
            ));
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "SizeValidator"
    }
}

/// Compose multiple validators into a pipeline.
///
/// Validators are executed in insertion order and short-circuit on the first
/// failure. Internally stores `Box<dyn Validator + Send + Sync>` to preserve
/// thread-safety when composed.
pub struct CompositeValidator {
    validators: Vec<Box<dyn Validator + Send + Sync + 'static>>,
}

impl CompositeValidator {
    /// Creates an empty `CompositeValidator` pipeline.
    #[must_use]
    pub fn new() -> Self {
        Self {
            validators: Vec::new(),
        }
    }

    /// Adds a validator to the pipeline (AND semantics).
    #[allow(clippy::should_implement_trait)]
    #[must_use]
    pub fn add<V: Validator + 'static>(mut self, validator: V) -> Self {
        self.validators
            .push(Box::new(validator) as Box<dyn Validator + Send + Sync>);
        self
    }
}

impl Default for CompositeValidator {
    fn default() -> Self {
        Self::new()
    }
}

// Intentionally do not implement std::ops::Add to avoid surprising semantics.

/// Boxed inner validators cannot derive `Debug`; render the pipeline by each
/// validator's diagnostic [`name`](Validator::name), in evaluation order.
impl fmt::Debug for CompositeValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut tuple = f.debug_tuple("CompositeValidator");
        for validator in &self.validators {
            tuple.field(&validator.name());
        }
        tuple.finish()
    }
}

impl Validator for CompositeValidator {
    fn validate(&self, payload: &[u8]) -> Result<()> {
        for v in &self.validators {
            v.validate(payload)?;
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "CompositeValidator"
    }
}

/// A type-specific validator created for a concrete FlatBuffer root type.
///
/// This validator verifies that the payload contains a valid FlatBuffer whose
/// root type is a specific generated table (e.g., `TelemetryEvent`).
#[derive(Clone)]
pub struct TypedValidator {
    opts: flatbuffers::VerifierOptions,
    verify: fn(
        &flatbuffers::VerifierOptions,
        &[u8],
    ) -> core::result::Result<(), flatbuffers::InvalidFlatbuffer>,
    name_static: &'static str,
}

impl TypedValidator {
    /// Creates a typed validator from a schema-specific verification function
    /// and a static name for diagnostics.
    ///
    /// Generated FlatBuffers table roots borrow from the payload, so pass a
    /// non-capturing closure around the generated `root_as_*_with_opts`
    /// function:
    ///
    /// ```
    /// use flatstream::TypedValidator;
    ///
    /// // With generated code this closure would call
    /// // `telemetry::root_as_telemetry_event_with_opts`; a string root stands
    /// // in here so the snippet compiles without a schema. The shape is the
    /// // same either way.
    /// let validator = TypedValidator::from_verify_named("TelemetryEvent", |opts, payload| {
    ///     flatbuffers::root_with_opts::<&str>(opts, payload).map(|_| ())
    /// });
    /// # let _ = validator;
    /// ```
    ///
    /// `tests/validation_integration.rs` uses the real generated verifier.
    pub fn from_verify_named(
        name: &'static str,
        verify: fn(
            &flatbuffers::VerifierOptions,
            &[u8],
        ) -> core::result::Result<(), flatbuffers::InvalidFlatbuffer>,
    ) -> Self {
        Self {
            opts: flatbuffers::VerifierOptions::default(),
            verify,
            name_static: name,
        }
    }

    /// Creates a typed validator from a schema-specific verification function.
    pub fn from_verify(
        verify: fn(
            &flatbuffers::VerifierOptions,
            &[u8],
        ) -> core::result::Result<(), flatbuffers::InvalidFlatbuffer>,
    ) -> Self {
        Self::from_verify_named("TypedValidator", verify)
    }

    /// Creates a typed validator with limits from a schema-specific verification function.
    pub fn with_limits_from_verify(
        max_depth: usize,
        max_tables: usize,
        verify: fn(
            &flatbuffers::VerifierOptions,
            &[u8],
        ) -> core::result::Result<(), flatbuffers::InvalidFlatbuffer>,
    ) -> Self {
        let opts = flatbuffers::VerifierOptions {
            max_depth,
            max_tables,
            ..Default::default()
        };
        Self {
            opts,
            verify,
            name_static: "TypedValidator",
        }
    }

    /// Creates a typed validator with limits and a static name.
    pub fn with_limits_from_verify_named(
        max_depth: usize,
        max_tables: usize,
        name: &'static str,
        verify: fn(
            &flatbuffers::VerifierOptions,
            &[u8],
        ) -> core::result::Result<(), flatbuffers::InvalidFlatbuffer>,
    ) -> Self {
        let opts = flatbuffers::VerifierOptions {
            max_depth,
            max_tables,
            ..Default::default()
        };
        Self {
            opts,
            verify,
            name_static: name,
        }
    }
}

// Intentionally no Default implementation for `TypedValidator` to prevent
// accidental construction of a no-op typed validator. Use the explicit
// schema-verifier constructors: `from_verify_named`,
// `with_limits_from_verify_named`, etc.

/// The verifier fn pointer has no useful `Debug` form; show the diagnostic
/// name the constructor registered.
impl fmt::Debug for TypedValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedValidator")
            .field("name", &self.name_static)
            .finish_non_exhaustive()
    }
}

impl Validator for TypedValidator {
    #[inline]
    fn validate(&self, payload: &[u8]) -> Result<()> {
        (self.verify)(&self.opts, payload)
            .map_err(|e| Error::validation_failed(self.name(), e.to_string()))
    }

    fn name(&self) -> &'static str {
        self.name_static
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use flatbuffers::FlatBufferBuilder;

    #[test]
    fn no_validator_is_noop() {
        let v = NoValidator;
        assert!(v.validate(b"anything").is_ok());
    }

    #[test]
    fn size_validator_bounds() {
        let v = SizeValidator::new(3, 5);
        assert!(v.validate(b"abc").is_ok());
        assert!(matches!(
            v.validate(b"ab"),
            Err(e) if matches!(e.kind(), ErrorKind::ValidationFailed { validator, .. } if *validator == "SizeValidator")
        ));
        assert!(matches!(
            v.validate(b"abcdef"),
            Err(e) if matches!(e.kind(), ErrorKind::ValidationFailed { validator, .. } if *validator == "SizeValidator")
        ));
    }

    fn build_empty_table() -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let start = b.start_table();
        let root = b.end_table(start);
        b.finish(root, None);
        b.finished_data().to_vec()
    }

    #[test]
    fn structural_validator_rejects_tiny_buffer() {
        let sv = TableRootValidator::new();
        let small = [0u8; 2];
        assert!(matches!(
            sv.validate(&small),
            Err(e) if matches!(e.kind(), ErrorKind::ValidationFailed { validator, .. } if *validator == "TableRootValidator")
        ));
    }

    #[test]
    fn structural_validator_accepts_valid_table() {
        let sv = TableRootValidator::new();
        let buf = build_empty_table();
        assert!(sv.validate(&buf).is_ok());
    }

    #[test]
    fn boxed_validators_render_debug_by_diagnostic_name() {
        // The manual Debug impls exist because boxed validators and verifier
        // fn pointers cannot derive one; pin the exact rendering so the
        // diagnostic names stay visible in logs.
        let composite = CompositeValidator::new()
            .add(SizeValidator::new(1, 10_000))
            .add(TableRootValidator::new());
        assert_eq!(
            format!("{composite:?}"),
            r#"CompositeValidator("SizeValidator", "TableRootValidator")"#
        );

        let typed = TypedValidator::from_verify_named("TelemetryEvent", |_, _| Ok(()));
        assert_eq!(
            format!("{typed:?}"),
            r#"TypedValidator { name: "TelemetryEvent", .. }"#
        );
    }

    #[test]
    fn composite_validator_runs_all() {
        let buf = build_empty_table();
        let composite = CompositeValidator::new()
            .add(SizeValidator::new(1, 10_000))
            .add(TableRootValidator::new());
        assert!(composite.validate(&buf).is_ok());

        let bad = b"ab";
        let composite = CompositeValidator::new().add(SizeValidator::new(3, 10));
        assert!(matches!(
            composite.validate(bad),
            Err(e) if matches!(e.kind(), ErrorKind::ValidationFailed { validator, .. } if *validator == "SizeValidator")
        ));
    }
}
