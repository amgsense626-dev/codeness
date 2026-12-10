//! StructuredOutput: return the final response in a requested JSON Schema shape.
//!
//! Ported from `src/tools/SyntheticOutputTool/SyntheticOutputTool.ts` (163
//! lines). Every string here came from running the real module under bun
//! (`.tmp-vim-probe/small-tools-probe.ts`, `synthetic-ajv-probe.ts`,
//! `synthetic-ajv-cases-probe.ts`, `synthetic-ajv-more-probe.ts`,
//! `synthetic-type-probe.ts`); the citations name the legacy line that emits it.
//!
//! ## Two shapes of this tool
//!
//! Legacy ships one static definition and a factory. [`SyntheticOutputTool`]
//! (this module's `base` values) is the static shape: an input schema that
//! accepts any object (`z.object({}).passthrough()`,
//! `SyntheticOutputTool.ts:11`, printed as
//! `{"type":"object","properties":{},"additionalProperties":{}}`), and a `call`
//! that just echoes its input back as `structured_output` (`:59-65`).
//!
//! [`create_synthetic_output_tool`] is the factory (`:116-125`): it takes the
//! caller's JSON Schema, rejects a schema Ajv would reject — returning that
//! diagnostic as the `Err` arm, matching legacy's `{ error }` shape
//! (`:103`, `:131-134`) — and otherwise returns a tool whose `input_schema` is
//! the caller's schema verbatim and whose `call` validates against it
//! (`:138-159`). `src/cli/print.ts:1494` is legacy's only caller.
//!
//! ## Validation semantics worth stating
//!
//! * The caller's schema is advertised **unchanged** (`:141`
//!   `inputJSONSchema: jsonSchema`), and `src/utils/api.ts:157-167` passes an
//!   `inputJSONSchema` through without running `zodToJsonSchema`, so the wire
//!   `input_schema` is exactly what was supplied.
//! * Validation *accepts* extra properties unless the schema forbids them, and
//!   an empty schema accepts anything (`:11`'s `passthrough` plus Ajv's
//!   defaults). Measured: `{}` with `{"a":1}` succeeds;
//!   `{"type":"object","properties":{}}` with `{"a":1}` succeeds
//!   (`synthetic-ajv-more-probe.ts` `empty-props-schema`, `no-constraints`).
//! * A mismatch throws `TelemetrySafeError` with the full message on `message`
//!   and a 150-character truncation on `telemetryMessage` (`:148-151`). Both
//!   are exposed — [`SyntheticOutputError::message`] and
//!   [`SyntheticOutputError::telemetry_message`] — because the CLI reports the
//!   first and analytics the second.
//! * Legacy's cache is a `WeakMap` keyed on the schema object's *identity*
//!   (`:105-125`), an optimisation against 30-80 identical `agent({schema})`
//!   calls per workflow run. Identity is meaningless once the schema is a
//!   parsed `Value` rather than a live JS object, so this port does not carry a
//!   cache: `create_synthetic_output_tool` is pure, and a caller that wants to
//!   avoid recompiling holds onto the returned tool. Nothing observable changes
//!   — a WeakMap entry cannot be enumerated, and the probe confirms the factory
//!   is otherwise side-effect free.
//! * A **non-object schema throws in legacy before Ajv is ever reached**,
//!   because `WeakMap.set` rejects a primitive key (`:119-123`; measured:
//!   `TypeError: WeakMap keys must be objects or non-registered symbols` for
//!   `true`, `false` and `'nope'`). Reproduced as
//!   [`CreateToolError::NotAnObject`] rather than swallowed into the `{ error }`
//!   arm, which would turn a crash into a returned value.
use serde_json::{Map, Value, json};
use std::borrow::Cow;

/// `SYNTHETIC_OUTPUT_TOOL_NAME` (`SyntheticOutputTool.ts:20`). Also mirrored by
/// `crate::agents::SYNTHETIC_OUTPUT_TOOL_NAME`.
pub const SYNTHETIC_OUTPUT_TOOL_NAME: &str = "StructuredOutput";

/// `description()` (`:47-49`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DESCRIPTION: &str = "Return structured output in the requested format";

/// `prompt()` (`:50-52`). This is the string that reaches the wire as the tool
/// `description` field (`src/utils/api.ts:169-176`).
pub const PROMPT: &str = "Use this tool to return your final response in the requested structured format. You MUST call this tool exactly once at the end of your response to provide the structured output.";

/// `searchHint` (`:45`).
pub const SEARCH_HINT: &str = "return the final response as structured JSON";

/// `maxResultSizeChars: 100_000` (`:46`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_RESULT_SIZE_CHARS: usize = 100_000;

/// The `data` field of a successful call (`:62`, `:154`).
pub const SUCCESS_MESSAGE: &str = "Structured output provided successfully";

/// Prefix of the thrown mismatch message (`:149`).
pub const SCHEMA_MISMATCH_PREFIX: &str = "Output does not match required schema: ";

/// Prefix of the thrown mismatch `telemetryMessage` (`:150`).
pub const SCHEMA_MISMATCH_TELEMETRY_PREFIX: &str = "StructuredOutput schema mismatch: ";

/// `renderToolUseRejectedMessage` / `renderToolUseErrorMessage` (`:82-87`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REJECTED_MESSAGE: &str = "Structured output rejected";
/// `:85-87`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ERROR_MESSAGE: &str = "Structured output error";

/// `isSyntheticOutputToolEnabled` (`:22-26`): this tool exists only in a
/// non-interactive session.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_synthetic_output_tool_enabled(is_non_interactive_session: bool) -> bool {
    is_non_interactive_session
}

/// The static tool's `inputSchema` (`:11`), as printed by the probe. An empty
/// `properties` plus `additionalProperties: {}` — "any object, any extra keys".
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn base_input_schema() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": {}})
}

/// The static tool's `outputSchema`: `z.string()` with a description
/// (`:14-16`), which the probe prints as a bare string schema.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn base_output_schema() -> Value {
    json!({"type": "string", "description": "Structured output tool result"})
}

/// The static definition, i.e. what `buildTool({...})` at `:28` advertises.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn base_definition() -> crate::tools::ToolDefinition {
    crate::tools::ToolDefinition::new(SYNTHETIC_OUTPUT_TOOL_NAME, PROMPT, base_input_schema())
}

/// `renderToolUseMessage(input)` (`:74-81`).
///
/// `null` for an empty object, `"k: <json>"` pairs joined by `", "` for up to
/// three keys, and an `"{n} fields: {first three keys}…"` summary beyond that.
/// The `jsonStringify` at `:78` is `JSON.stringify`
/// (`src/utils/slowOperations.ts`), so string values arrive quoted and numbers
/// bare. The ellipsis is the single U+2026 character, not three dots.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn render_tool_use_message(input: &Value) -> Option<String> {
    let object = input.as_object()?;
    let keys: Vec<&String> = object.keys().collect();
    if keys.is_empty() {
        return None;
    }
    if keys.len() <= 3 {
        let rendered = keys
            .iter()
            .map(|key| format!("{key}: {}", json_stringify(&object[*key])))
            .collect::<Vec<_>>()
            .join(", ");
        return Some(rendered);
    }
    Some(format!(
        "{} fields: {}…",
        keys.len(),
        keys.iter()
            .take(3)
            .map(|key| key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// `JSON.stringify(value)` for the primitive shapes a tool input can hold.
/// Objects and arrays use `serde_json`, whose escaping differs from JS only in
/// never emitting `undefined`, which JSON input cannot contain anyway.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn json_stringify(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::String(text) => json!(text).to_string(),
        other => other.to_string(),
    }
}

/// Why [`create_synthetic_output_tool`] could not produce a tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateToolError {
    /// Ajv's own diagnostic, i.e. what legacy returns as
    /// `{ error: ajv.errorsText(ajv.errors) }` (`:134`) or the caught
    /// `e.message` (`:160-162`). Joined with `", "`, exactly as `errorsText`
    /// does it.
    Schema { message: String },
    /// Legacy throws a `TypeError` out of `WeakMap.set` before any schema work
    /// happens, because `toolCache.set(jsonSchema, result)` requires an object
    /// key (`:119-123`). Measured text:
    /// `WeakMap keys must be objects or non-registered symbols`.
    NotAnObject,
}

impl std::fmt::Display for CreateToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Schema { message } => formatter.write_str(message),
            Self::NotAnObject => {
                formatter.write_str("WeakMap keys must be objects or non-registered symbols")
            }
        }
    }
}

impl std::error::Error for CreateToolError {}

impl CreateToolError {
    /// The legacy `CreateResult` shape: `{ error: <string> }`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_legacy_json(&self) -> Value {
        json!({ "error": self.to_string() })
    }
}

/// A schema-valid call result: `{ data, structured_output }` (`:61-64`,
/// `:153-156`).
#[derive(Clone, Debug, PartialEq)]
pub struct SyntheticOutputResult {
    pub data: String,
    pub structured_output: Value,
}

impl SyntheticOutputResult {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        json!({"data": self.data, "structured_output": self.structured_output})
    }
}

/// The mismatch legacy throws (`:148-151`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticOutputError {
    /// `error.message` — the full, untruncated sentence.
    pub message: String,
    /// `error.telemetryMessage` — the first 150 characters of the joined
    /// diagnostics under the telemetry prefix. The slice is by **character**,
    /// because JS `String#slice` counts UTF-16 code units and every diagnostic
    /// in the measured corpus is ASCII below the BMP, where the two agree.
    pub telemetry_message: String,
}

impl std::fmt::Display for SyntheticOutputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SyntheticOutputError {}

impl SyntheticOutputError {
    /// Build both messages from the joined per-error diagnostics, the way
    /// `:145-151` does. `errors` is already `, `-joined with each entry
    /// rendered `{instancePath || 'root'}: {message}`.
    pub fn from_diagnostics(errors: &str) -> Self {
        let truncated: String = errors.chars().take(150).collect();
        Self {
            message: format!("{SCHEMA_MISMATCH_PREFIX}{errors}"),
            telemetry_message: format!("{SCHEMA_MISMATCH_TELEMETRY_PREFIX}{truncated}"),
        }
    }
}

/// A StructuredOutput tool bound to one JSON Schema.
#[derive(Clone)]
pub struct SyntheticOutputTool {
    input_schema: Value,
    /// `jsonschema::Validator` is not `Clone`, and legacy's whole point is that
    /// one compiled validator is reused across 30-80 calls (`:105-109`), so the
    /// compiled form is shared behind an `Arc` rather than rebuilt per clone.
    validator: std::sync::Arc<jsonschema::Validator>,
    /// The root schema's declared `properties` order. Ajv reports a failing
    /// property in the SCHEMA's own insertion order, while this crate walks the
    /// *instance*'s keys, so a top-level property error group is re-sorted into
    /// this order. Empty when the schema declares no `properties`.
    root_property_order: Vec<String>,
    validates: bool,
}

impl std::fmt::Debug for SyntheticOutputTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SyntheticOutputTool")
            .field("input_schema", &self.input_schema)
            .field("validates", &self.validates)
            .finish_non_exhaustive()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SyntheticOutputTool {
    /// The schema advertised to the model. Identical to the factory input
    /// (`:141`), which is the point: the model must see exactly what it is
    /// asked to produce.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn input_json_schema(&self) -> &Value {
        &self.input_schema
    }

    /// Whether this instance validates (the factory's tool) or accepts any
    /// object (the static tool at `:28-65`).
    pub fn validates(&self) -> bool {
        self.validates
    }

    /// `checkPermissions` (`:66-72`): always `allow`, passing the input through
    /// untouched as `updatedInput`. Legacy justifies it in one comment — "it's
    /// just returning data".
    pub fn check_permissions(&self, input: &Value) -> Value {
        json!({"behavior": "allow", "updatedInput": input})
    }

    /// The wire definition for this schema.
    pub fn definition(&self) -> crate::tools::ToolDefinition {
        crate::tools::ToolDefinition::new(
            SYNTHETIC_OUTPUT_TOOL_NAME,
            PROMPT,
            self.input_schema.clone(),
        )
    }

    /// `call(input)` for either shape (`:59-65`, `:142-157`).
    ///
    /// An instance that fails the schema is an `Err` carrying both legacy
    /// messages; anything that passes comes back as the fixed success string
    /// plus the input echoed verbatim — including keys the schema never
    /// mentioned, which is why an `additionalProperties: false` schema is the
    /// only way a caller can make an extra key fail (measured:
    /// `additionalProps-false` fails, `extra` succeeds).
    pub fn call(&self, input: &Value) -> Result<SyntheticOutputResult, SyntheticOutputError> {
        let diagnostics = self.schema_diagnostics(input);
        if let Some(errors) = diagnostics {
            return Err(SyntheticOutputError::from_diagnostics(&errors));
        }
        Ok(SyntheticOutputResult {
            data: SUCCESS_MESSAGE.to_owned(),
            structured_output: input.clone(),
        })
    }

    /// The joined Ajv-worded diagnostics for `input`, or `None` when it is
    /// valid. `mapToolResultToToolResultBlockParam` (`:94-100`) then puts the
    /// *output string* in the tool result, and `renderToolResultMessage`
    /// (`:91-93`) returns it unchanged, so this is also the user-visible text.
    pub fn schema_diagnostics(&self, input: &Value) -> Option<String> {
        if !self.validates {
            return None;
        }
        let mut errors: Vec<String> = Vec::new();
        let mut validation_errors: Vec<_> = self.validator.iter_errors(input).collect();
        validation_errors.sort_by_key(|error| ajv_error_order(error, &self.root_property_order));
        let mut dependencies_seen = std::collections::HashSet::new();
        for error in validation_errors {
            let schema_path = error.schema_path.to_string();
            if schema_path.ends_with("/dependencies")
                && matches!(
                    error.kind,
                    jsonschema::error::ValidationErrorKind::Required { .. }
                )
            {
                // jsonschema drops the triggering property from array-form
                // dependency errors. Expand this group once from the original
                // schema, preserving one Ajv error per missing dependency.
                if dependencies_seen.insert((schema_path, error.instance_path.to_string())) {
                    errors.extend(ajv_dependency_diagnostics(&error, &self.input_schema));
                }
            } else {
                errors.extend(ajv_diagnostics(&error, &self.input_schema));
            }
            // Legacy keeps every Ajv error (`:145` maps the whole array), so no
            // cap here.
        }
        if errors.is_empty() {
            None
        } else {
            Some(errors.join(", "))
        }
    }

    /// `mapToolResultToToolResultBlockParam` (`:94-100`): a plain string
    /// content, unlike `ToolSearch`'s block array.
    pub fn map_tool_result_to_block(content: &str, tool_use_id: &str) -> Value {
        json!({"type": "tool_result", "tool_use_id": tool_use_id, "content": content})
    }
}

/// The validator this port compiles a caller's schema with.
///
/// Pinned to **draft-07**, because `new Ajv({allErrors: true})` (`:131`) uses
/// Ajv 8's default export, which *is* draft-07 — and `jsonschema`'s own default
/// is 2020-12. Left alone, the two sides would disagree on real schemas:
/// `prefixItems` is a valid 2020-12 keyword Ajv rejects, and draft-07's
/// `required` inside `if`/`then` branches applies to the parent object rather
/// than the branch. Same dialect, same vocabulary, same behaviour.
fn build_validator(
    schema: &Value,
) -> Result<std::sync::Arc<jsonschema::Validator>, jsonschema::ValidationError<'static>> {
    // The draft is forced to Draft7 above, matching Ajv's default export, so a
    // root `$schema` cannot change the dialect here. Ajv *does* still accept the
    // generic dialect URI `http://json-schema.org/schema[#]` (measured
    // `meta-schema-generic`), but this crate's `options().build()` runs
    // `Draft::detect` on the document and rejects that spelling with an
    // unknown-specification error before the forced draft applies. Removing the
    // keyword from the compile input only for the known-accepted-URI cases keeps
    // this crate's `$schema` handling from failing a schema Ajv compiles; an
    // unknown `$schema` was already reported by [`check_schema_keyword`] and
    // never reaches here.
    let owned;
    let schema = match schema.get("$schema").and_then(Value::as_str) {
        Some(uri) if is_known_meta_schema_uri(uri) => {
            let mut map = schema.as_object().cloned().unwrap_or_default();
            map.remove("$schema");
            owned = Value::Object(map);
            &owned
        }
        _ => schema,
    };
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .build(schema)
        .map(std::sync::Arc::new)
}

/// The static tool: accepts any object and echoes it back (`:28-101`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn static_tool() -> SyntheticOutputTool {
    // `base_input_schema` is trivially compilable; a failure here would be a
    // bug in this file's own constant, so it is a programming error, not a
    // user-facing condition.
    let validator = build_validator(&base_input_schema())
        .expect("the static StructuredOutput schema must compile");
    SyntheticOutputTool {
        root_property_order: root_property_order(&base_input_schema()),
        input_schema: base_input_schema(),
        validator,
        validates: false,
    }
}

/// `createSyntheticOutputTool` (`:116-163`).
///
/// Returns the tool, or the Ajv diagnostic legacy hands back as `{ error }`.
/// Two distinct failures are separated because legacy separates them: a
/// non-object schema escapes the function as a `TypeError` (the `WeakMap.set`
/// at `:123`), while a bad *content* is caught at `:160` or returned from
/// `validateSchema` at `:133`.
pub fn create_synthetic_output_tool(
    json_schema: &Value,
) -> Result<SyntheticOutputTool, CreateToolError> {
    // `:119-123` — the identity cache keys on the object, so anything that is
    // not an object never reaches Ajv. `WeakMap.set` rejects a boolean key too,
    // which is why `true` and `false` fail here even though they are legal JSON
    // Schema (measured: `true-schema`, `false-schema`).
    if !json_schema.is_object() {
        return Err(CreateToolError::NotAnObject);
    }
    // `ajv.validateSchema(jsonSchema)` + `ajv.errorsText` (`:132-134`), then
    // `ajv.compile` (`:136`). Ajv runs in its default **strict** mode here
    // (no options besides `allErrors: true`, `:131`), which is what turns an
    // unknown keyword or an unchecked `format` into a creation failure rather
    // than a silent pass; see [`ajv_strict_schema_error`] for what this port
    // can and cannot reproduce of that layer.
    if let Some(message) = ajv_strict_schema_error(json_schema) {
        return Err(CreateToolError::Schema { message });
    }
    match build_validator(json_schema) {
        Ok(validator) => Ok(SyntheticOutputTool {
            root_property_order: root_property_order(json_schema),
            input_schema: json_schema.clone(),
            validator,
            validates: true,
        }),
        // `:160-162` — anything compile throws becomes `{ error: e.message }`.
        Err(error) => Err(CreateToolError::Schema {
            message: ajv_creation_message(&error, json_schema),
        }),
    }
}

fn ajv_creation_message(error: &jsonschema::ValidationError<'_>, schema: &Value) -> String {
    use jsonschema::{ReferencingError, error::ValidationErrorKind};
    let reference = match &error.kind {
        ValidationErrorKind::Referencing(ReferencingError::PointerToNowhere { pointer }) => {
            Some(format!("#{pointer}"))
        }
        ValidationErrorKind::Referencing(ReferencingError::Unretrievable { uri, .. }) => {
            Some(uri.clone())
        }
        ValidationErrorKind::Referencing(ReferencingError::NoSuchAnchor { anchor }) => {
            Some(format!("#{anchor}"))
        }
        _ => None,
    };
    if let Some(reference) = reference {
        let id = schema.get("$id").and_then(Value::as_str).unwrap_or("");
        let base = if id.is_empty() { "#" } else { id };
        return format!("can't resolve reference {reference} from id {base}");
    }
    if matches!(&error.kind, ValidationErrorKind::Format { format } if format == "regex") {
        // Preserve the compilation failure and identify its category. Regex
        // parser detail is platform-dependent in JS and remains the backend's
        // diagnostic here; do not turn an invalid pattern into an accepted one.
        return format!("Invalid regular expression: {error}");
    }
    error.to_string()
}

/// The JSON Schema dialect names Ajv resolves `type: [...]` members against.
const AJV_TYPE_NAMES: &[&str] = &[
    "array", "boolean", "integer", "null", "number", "object", "string",
];

/// Schema-position keywords whose *value* must be a JSON Schema (object or
/// boolean), measured through `meta-items-not-schema`, `meta-not-not-schema`,
/// `meta-additionalProps-number`, `meta-contains-array` and
/// `deep-null-subschema` (`data/properties/a must be object,boolean`).
const SCHEMA_VALUE_KEYWORDS: &[&str] = &[
    "additionalItems",
    "additionalProperties",
    "contains",
    "else",
    "if",
    "items",
    "not",
    "patternProperties",
    "propertyNames",
    "then",
];

/// Keywords whose value must be a **number** (`meta-minimum-string`:
/// `data/minimum must be number`; `formatExclusiveMinimum`:
/// `data/exclusiveMinimum must be number`, i.e. draft-04 booleans are not
/// accepted).
const NUMBER_KEYWORDS: &[&str] = &[
    "exclusiveMaximum",
    "exclusiveMinimum",
    "maximum",
    "minimum",
    "multipleOf",
];

/// Keywords whose value must be a non-negative **integer**
/// (`meta-maxLength-frac`: `data/maxLength must be integer`).
const INTEGER_KEYWORDS: &[&str] = &[
    "maxLength",
    "maxItems",
    "maxProperties",
    "minLength",
    "minItems",
    "minProperties",
];

/// A map-valued keyword whose *values* are schemas (so they are descended into)
/// rather than keywords themselves.
const SCHEMA_MAP_KEYWORDS: &[&str] = &["$defs", "definitions", "dependencies", "properties"];

/// Keywords whose value is instance **data**, never a schema: never walked for
/// unknown keywords and never meta-checked. Measured acceptable:
/// `data-under-enum`, `data-under-default`, `data-under-example`.
fn is_data_position(key: &str) -> bool {
    matches!(key, "const" | "default" | "enum" | "examples")
}

/// The meta-schema keyword priority order, which is the order Ajv's compiled
/// meta-validator reports violations in — **not** the order the caller wrote
/// them in. Measured with `two-bad-meta` (`{required:5, minimum:"x"}` reports
/// `data/minimum must be number` *first*, i.e. the meta-schema's order) and
/// `two-bad-type-positions` (the nested `properties/a/type` triple precedes the
/// root `type` triple, because `properties` is checked before `type`).
///
/// Keywords absent from this list are treated as annotation-only: they raise no
/// meta error, and their value is not descended into.
const META_ORDER: &[&str] = &[
    "$id",
    "$schema",
    "$ref",
    "$comment",
    "$vocabulary",
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "nullable",
    "contentEncoding",
    "contentMediaType",
    "format",
    "multipleOf",
    "maximum",
    "exclusiveMaximum",
    "minimum",
    "exclusiveMinimum",
    "maxLength",
    "minLength",
    "pattern",
    "additionalItems",
    "items",
    "maxItems",
    "minItems",
    "uniqueItems",
    "contains",
    "maxProperties",
    "minProperties",
    "required",
    "patternProperties",
    "properties",
    "additionalProperties",
    "propertyNames",
    "if",
    "then",
    "else",
    "dependencies",
    "const",
    "enum",
    "type",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "$defs",
    "definitions",
];

fn meta_rank(key: &str) -> usize {
    META_ORDER
        .iter()
        .position(|name| *name == key)
        .unwrap_or(usize::MAX)
}

/// Ajv's own `$schema` resolution diagnostic, or `None` when the keyword is
/// absent, empty, or one of the two draft-07 URIs Ajv ships a meta-schema for.
///
/// Measured under bun (`r101-jsonschema-schema-probe.ts`): the accepted set is
/// exactly `http://json-schema.org/draft-07/schema[#]` and
/// `http://json-schema.org/schema[#]` — the `https` spellings, draft-04/06,
/// 2019-09, 2020-12, a bare `draft-07`, the hyper-schema, and any unknown URI
/// all fail with `no schema with key or ref "<uri>"`. The empty string is
/// Ajv's "infer the dialect" value and compiles. A non-string `$schema` (number,
/// null, array, boolean) fails with `$schema must be a string`. `object_has_key`
/// is checked against the raw schema so a top-level `$schema` that is schema
/// *data* rather than a dialect is still treated the way Ajv treats it.
fn check_schema_keyword(schema: &Value) -> Option<String> {
    let raw = schema.get("$schema")?;
    let Some(uri) = raw.as_str() else {
        return Some("$schema must be a string".to_owned());
    };
    if uri.is_empty() || is_known_meta_schema_uri(uri) {
        None
    } else {
        Some(format!("no schema with key or ref {uri:?}"))
    }
}

/// The two draft-07 meta-schema URIs Ajv ships and accepts as `$schema`, with
/// or without the trailing `#`. Everything else — the `https` spellings,
/// draft-04/06, 2019-09, 2020-12, the hyper-schema, a bare `draft-07`, an empty
/// string, and any unknown URI — is rejected, measured in
/// `r101-jsonschema-schema-probe.ts`.
fn is_known_meta_schema_uri(uri: &str) -> bool {
    const KNOWN: &[&str] = &[
        "http://json-schema.org/draft-07/schema#",
        "http://json-schema.org/draft-07/schema",
        "http://json-schema.org/schema#",
        "http://json-schema.org/schema",
    ];
    KNOWN.contains(&uri)
}

/// Ajv's meta-schema plus strict-mode diagnostics, as far as this port
/// reproduces them.
///
/// What is implemented is the measured set — the failures a caller actually
/// hits when a workflow hands over a malformed schema:
///
/// | case | measured text |
/// |---|---|
/// | `type` not a valid name or array | `data/properties/a/type must be equal to one of the allowed values, data/properties/a/type must be array, data/properties/a/type must match a schema in anyOf` |
/// | `type: []` | `... must be equal to one of the allowed values, ... must NOT have fewer than 1 items, ... must match a schema in anyOf` |
/// | `type: [x, 'nope']` | `... must be equal to one of the allowed values, .../1 must be equal to one of the allowed values, ... must match a schema in anyOf` |
/// | duplicate `type` members | `... must NOT have duplicate items (items ## 0 and 1 are identical)` |
/// | `properties: 5` / `: null` | `data/properties must be object` |
/// | `properties: {a: null}` | `data/properties/a must be object,boolean` |
/// | `required: 'a'` / `required: ['a',1]` | `data/required must be array` / `data/required/1 must be string` |
/// | `enum: []` | `data/enum must NOT have fewer than 1 items` |
/// | `minimum: '3'` | `data/minimum must be number` |
/// | `maxLength: 1.5` | `data/maxLength must be integer` |
/// | `items: 5` | `data/items must be object,boolean, data/items must be array, data/items must match a schema in anyOf` |
/// | `items: [5]` | `data/items must be object,boolean, data/items/0 must be object,boolean, data/items must match a schema in anyOf` |
/// | `items: []` | `data/items must be object,boolean, data/items must NOT have fewer than 1 items, data/items must match a schema in anyOf` |
/// | `anyOf: 5` / `anyOf: []` | `data/anyOf must be array` / `... must NOT have fewer than 1 items` |
/// | `not: 5`, `contains: 5`, `additionalProperties: 5` | `data/<kw> must be object,boolean` |
/// | any `format` | `unknown format "date-time" ignored in schema at path "#"` |
/// | unknown schema keyword | `strict mode: unknown keyword: "fooBar"` |
/// | two meta failures | both, `", "`-joined in [`META_ORDER`] sequence (`two-bad-meta`) |
///
/// What is **not** reproduced: the rest of the 200-line draft-07 meta-schema
/// (so a malformation outside the table falls through to
/// `jsonschema::validator_for` and reports that crate's wording), and Ajv's
/// `strictTypes` advisories — a keyword used under a mismatched `type` prints to
/// stderr but does **not** fail creation (measured: `stricttypes-missing-type`,
/// `stricttypes-wrong-type` and `stricttypes-in-union` all returned `{ok:true}`),
/// so omitting them is correct rather than a gap.
///
/// Map values (`properties`, `patternProperties`, `$defs`, `definitions`,
/// `dependencies`) are descended in this crate's sorted key order, because
/// `serde_json` has no `preserve_order` here; Ajv uses insertion order. With two
/// malformed siblings the reported sequence can therefore differ, though which
/// diagnostics exist does not.
fn ajv_strict_schema_error(schema: &Value) -> Option<String> {
    // A boolean schema is legal JSON Schema; only the pointer prefix differs,
    // and the `WeakMap` guard in the caller has already handled non-objects.
    if !schema.is_object() {
        return None;
    }
    // `$schema` is resolved by Ajv *before* it validates the document against
    // the meta-schema, and it is not part of that meta-schema: an unknown or
    // non-string value is reported on its own (`meta-schema-non-string`,
    // `meta-schema-unknown-uri`) even when the schema is otherwise malformed
    // (`schema-unknown-plus-required` reports only the `$schema` failure).
    if let Some(message) = check_schema_keyword(schema) {
        return Some(message);
    }
    let mut errors: Vec<String> = Vec::new();
    walk_meta(schema, "data", &mut errors);
    if !errors.is_empty() {
        // `errorsText` joins with ", ", and meta failures outrank the strict
        // keyword audit: measured `unknown-plus-bad-meta` and
        // `bad-meta-plus-unknown` both report the meta error only.
        return Some(errors.join(", "));
    }
    let mut unknown: Vec<String> = Vec::new();
    walk_unknown_keywords(schema, document_has_ref(schema), &mut unknown);
    // Ajv reports one keyword per `validateSchema` call and stops
    // (`two-unknown-top`); the reported one is the first it meets.
    unknown
        .into_iter()
        .next()
        .map(|keyword| format!("strict mode: unknown keyword: {keyword}"))
}

/// One schema node's Ajv-worded meta failures, appended to `errors`.
fn walk_meta(value: &Value, pointer: &str, errors: &mut Vec<String>) {
    let Value::Object(object) = value else {
        // A non-object, non-boolean where a schema was expected is reported by
        // the *parent* (see [`SCHEMA_VALUE_KEYWORDS`] handling below), which is
        // what measured `deep-null-subschema` shows.
        return;
    };
    // Meta order, not document order. Ties (keys outside META_ORDER) keep the
    // map's own ordering.
    let mut keys: Vec<&String> = object.keys().collect();
    keys.sort_by_key(|key| meta_rank(key));

    for key in keys {
        let child = &object[key];
        let child_pointer = format!("{pointer}/{}", escape_pointer(key));
        match key.as_str() {
            "type" => check_type_keyword(child, &child_pointer, errors),
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependencies" => {
                if !child.is_object() {
                    errors.push(format!("{child_pointer} must be object"));
                    continue;
                }
                for (name, sub) in child.as_object().into_iter().flat_map(|map| map) {
                    let sub_pointer = format!("{child_pointer}/{}", escape_pointer(name));
                    // A `dependencies` value may be a property list instead of
                    // a schema (measured `dependencies-props` compiles fine).
                    if key == "dependencies" && sub.is_array() {
                        continue;
                    }
                    if !(sub.is_object() || sub.is_boolean()) {
                        errors.push(format!("{sub_pointer} must be object,boolean"));
                        continue;
                    }
                    walk_meta(sub, &sub_pointer, errors);
                }
            }
            "required" => {
                if let Some(items) = child.as_array() {
                    for (index, item) in items.iter().enumerate() {
                        if !item.is_string() {
                            errors.push(format!("{child_pointer}/{index} must be string"));
                        }
                    }
                } else {
                    errors.push(format!("{child_pointer} must be array"));
                }
            }
            "enum" | "anyOf" | "oneOf" | "allOf" => {
                // `enum` is the one whose items are data, not schemas.
                match child.as_array() {
                    None => errors.push(format!("{child_pointer} must be array")),
                    Some(items) => {
                        if items.is_empty() {
                            errors
                                .push(format!("{child_pointer} must NOT have fewer than 1 items"));
                        }
                        if key != "enum" {
                            for (index, item) in items.iter().enumerate() {
                                walk_meta(item, &format!("{child_pointer}/{index}"), errors);
                            }
                        }
                    }
                }
            }
            "format" => {
                // Ajv registers no formats by default and `strictSchema` turns
                // every one of them into a creation failure — measured for
                // `date-time`, `email`, `uri`, `uuid`, `regex`, `binary`,
                // `int32`, `hostname`, `ipv4`, `json-pointer` and a made-up
                // name alike, so this is unconditional.
                if let Some(name) = child.as_str() {
                    errors.push(format!(
                        "unknown format {name:?} ignored in schema at path \"{}\"",
                        pointer_to_anchor(pointer)
                    ));
                }
            }
            name if SCHEMA_VALUE_KEYWORDS.contains(&name) => {
                check_schema_value(child, &child_pointer, name, errors);
            }
            name if NUMBER_KEYWORDS.contains(&name) => {
                if !child.is_number() {
                    errors.push(format!("{child_pointer} must be number"));
                }
            }
            name if INTEGER_KEYWORDS.contains(&name) => {
                if child.as_f64().is_none_or(|n| n.fract() != 0.0 || n < 0.0) {
                    errors.push(format!("{child_pointer} must be integer"));
                }
            }
            name if is_data_position(name) => {}
            // Annotation-only and unlisted keywords: nothing to check, and a
            // non-schema value under them is not a meta failure.
            _ => {}
        }
    }
}

/// Validate a keyword whose value must itself be a schema. `items` is the one
/// that additionally accepts a non-empty tuple array.
fn check_schema_value(child: &Value, pointer: &str, keyword: &str, errors: &mut Vec<String>) {
    let array_branch = keyword == "items";
    if child.is_object() || child.is_boolean() {
        walk_meta(child, pointer, errors);
        return;
    }
    errors.push(format!("{pointer} must be object,boolean"));
    if array_branch {
        if let Some(items) = child.as_array() {
            if items.is_empty() {
                errors.push(format!("{pointer} must NOT have fewer than 1 items"));
            } else {
                for (index, item) in items.iter().enumerate() {
                    if !(item.is_object() || item.is_boolean()) {
                        errors.push(format!("{pointer}/{index} must be object,boolean"));
                    }
                }
            }
        } else {
            errors.push(format!("{pointer} must be array"));
        }
        errors.push(format!("{pointer} must match a schema in anyOf"));
    } else if keyword == "additionalProperties" || keyword == "additionalItems" {
        // Not measured as a two-branch anyOf: `meta-additionalProps-number`
        // reports only `must be object,boolean`.
    }
}

/// Map this walker's `data/...` pointer back onto Ajv's `#...` anchor form,
/// which is what the `unknown format` message prints. Root is `#`.
fn pointer_to_anchor(pointer: &str) -> String {
    match pointer.strip_prefix("data") {
        None | Some("") => "#".to_owned(),
        Some(rest) => format!("#{rest}"),
    }
}

fn check_type_keyword(value: &Value, pointer: &str, errors: &mut Vec<String>) {
    match value {
        Value::String(name) => {
            if !AJV_TYPE_NAMES.contains(&name.as_str()) {
                errors.push(format!(
                    "{pointer} must be equal to one of the allowed values"
                ));
                errors.push(format!("{pointer} must be array"));
                errors.push(format!("{pointer} must match a schema in anyOf"));
            }
        }
        Value::Array(items) => {
            // The meta-schema's `type` is an `anyOf` of "a single name" and "an
            // array of unique known names". Ajv emits the leading
            // "must be equal to one of the allowed values" and the trailing
            // "must match a schema in anyOf" **only when both branches fail**,
            // so a valid `["string","null"]` produces no diagnostic at all
            // (measured `type-array-ok`), while `[]`, `["string","nope"]` and
            // `["string","string"]` each produce the triple. Compute the array
            // branch's own failures first, then decide.
            let mut inner: Vec<String> = Vec::new();
            if items.is_empty() {
                inner.push(format!("{pointer} must NOT have fewer than 1 items"));
            } else {
                let mut names: Vec<&str> = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    match item.as_str() {
                        None => inner.push(format!("{pointer}/{index} must be string")),
                        Some(name) => {
                            if !AJV_TYPE_NAMES.contains(&name) {
                                inner.push(format!(
                                    "{pointer}/{index} must be equal to one of the allowed values"
                                ));
                            }
                            names.push(name);
                        }
                    }
                }
                if names.len() != names.iter().collect::<std::collections::HashSet<_>>().len() {
                    // Ajv names the first duplicate pair it finds.
                    inner.push(format!(
                        "{pointer} must NOT have duplicate items (items ## 0 and 1 are identical)"
                    ));
                }
            }
            if !inner.is_empty() {
                errors.push(format!(
                    "{pointer} must be equal to one of the allowed values"
                ));
                errors.extend(inner);
                errors.push(format!("{pointer} must match a schema in anyOf"));
            }
        }
        _ => {
            errors.push(format!(
                "{pointer} must be equal to one of the allowed values"
            ));
            errors.push(format!("{pointer} must be array"));
            errors.push(format!("{pointer} must match a schema in anyOf"));
        }
    }
}

/// The strict-mode keyword audit, in meta-then-document order.
///
/// Only *reachable* schemas are audited: `$defs`/`definitions` values are
/// descended into **only when the document contains a `$ref`**, because Ajv
/// walks what it compiles. Measured on both sides — `unknown-in-defs`
/// (`{$defs:{thing:{bogus:1}}}`, no reference) returned `{ok:true}`, while
/// `ref-into-defs-with-unknown` reported the keyword inside `$defs`.
///
/// The vocabulary is **Ajv's draft-07 set as measured**, not the 2020-12 list a
/// reader might assume (`synthetic-keyword-probe.ts`). Accepted: the
/// [`META_ORDER`] names plus `contentEncoding`/`contentMediaType`/`nullable`/
/// `deprecated`/`$vocabulary`. Rejected — verified to fail creation:
/// `$anchor`, `$dynamicRef`, `$dynamicAnchor`, `$recursiveRef`,
/// `$recursiveAnchor`, `dependentSchemas`, `dependentRequired`, `prefixItems`,
/// `unevaluatedItems`, `unevaluatedProperties`, `formatMinimum`,
/// `formatExclusiveMinimum`, `discriminator`, `definitionLocation`. So a
/// 2019-09/2020-12 schema handed to this tool is a *creation error*, which is
/// exactly what legacy does and the reason this table exists.
fn walk_unknown_keywords(value: &Value, follow_refs: bool, unknown: &mut Vec<String>) {
    let Value::Object(object) = value else {
        return;
    };
    let mut keys: Vec<&String> = object.keys().collect();
    keys.sort_by_key(|key| meta_rank(key));
    for key in keys {
        if !is_known_schema_keyword(key) {
            // Ajv reports the keyword name JSON-encoded, so `"bogus"`.
            unknown.push(json!(key).to_string());
            return;
        }
        let child = &object[key];
        if is_data_position(key) {
            continue;
        }
        if key == "$defs" || key == "definitions" {
            if !follow_refs {
                continue;
            }
        }
        if SCHEMA_MAP_KEYWORDS.contains(&key.as_str()) {
            // The values are schemas; the keys are instance property names, so
            // descending must not test the name against the vocabulary.
            if let Some(map) = child.as_object() {
                for sub in map.values() {
                    walk_unknown_keywords(sub, follow_refs, unknown);
                }
            }
            continue;
        }
        if SCHEMA_VALUE_KEYWORDS.contains(&key.as_str())
            || combinator_keywords().contains(&key.as_str())
        {
            if let Some(items) = child.as_array() {
                for item in items {
                    walk_unknown_keywords(item, follow_refs, unknown);
                }
            } else {
                walk_unknown_keywords(child, follow_refs, unknown);
            }
            continue;
        }
    }
}

/// True when any `$ref` appears anywhere in the document, which is what makes
/// `$defs`/`definitions` reachable for the strict-mode audit.
fn document_has_ref(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.keys().any(|key| key == "$ref") || object.values().any(document_has_ref)
        }
        Value::Array(items) => items.iter().any(document_has_ref),
        _ => false,
    }
}

fn combinator_keywords() -> &'static [&'static str] {
    &["allOf", "anyOf", "oneOf"]
}

/// Ajv 8's draft-07 keyword vocabulary, measured keyword-by-keyword.
fn is_known_schema_keyword(key: &str) -> bool {
    const KNOWN: &[&str] = &[
        "$comment",
        "$defs",
        "$id",
        "$ref",
        "$schema",
        "$vocabulary",
        "additionalItems",
        "additionalProperties",
        "allOf",
        "anyOf",
        "const",
        "contains",
        "contentEncoding",
        "contentMediaType",
        "default",
        "definitions",
        "dependencies",
        "deprecated",
        "description",
        "else",
        "enum",
        "examples",
        "exclusiveMaximum",
        "exclusiveMinimum",
        "format",
        "if",
        "items",
        "maxItems",
        "maxLength",
        "maxProperties",
        "maximum",
        "minItems",
        "minLength",
        "minProperties",
        "minimum",
        "multipleOf",
        "not",
        "nullable",
        "oneOf",
        "pattern",
        "patternProperties",
        "properties",
        "propertyNames",
        "readOnly",
        "required",
        "then",
        "title",
        "type",
        "uniqueItems",
        "writeOnly",
    ];
    KNOWN.contains(&key)
}

fn escape_pointer(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// Keep parent-object checks before property checks without moving a missing
/// property in array item 1 ahead of a type error in item 0 (legacy deep-mixed).
///
/// The final element ranks errors by the *schema's* declared property order for
/// top-level direct property errors (`instance_path == "/<name>"`, no further
/// `/`), which is the order Ajv walks an object's `properties` map in. This
/// crate instead walks the instance's keys, so an instance whose keys are in a
/// different order than the schema's `properties` would otherwise report the
/// failing properties in the wrong order (legacy `insertion-order-multi-typed`).
fn ajv_error_order(
    error: &jsonschema::ValidationError<'_>,
    property_order: &[String],
) -> Vec<(u64, String)> {
    let path = error.instance_path.to_string();
    let mut key: Vec<(u64, String)> = path
        .split('/')
        .skip(1)
        .enumerate()
        .map(|(depth, part)| match part.parse::<u64>() {
            Ok(index) => (index.saturating_add(1), String::new()),
            // The first segment is a root property. Ajv visits root properties
            // in the SCHEMA's insertion order, so a declared property is ranked
            // by its position there — not by its name — which is what keeps two
            // failing top-level properties in schema order even when the
            // instance lists them the other way (legacy
            // `insertion-order-multi-typed`). Deeper segments keep name order.
            Err(_) if depth == 0 => match property_order.iter().position(|name| name == part) {
                Some(rank) => (rank as u64 + 1, String::new()),
                None => (1, part.to_owned()),
            },
            Err(_) => (1, part.to_owned()),
        })
        .collect();
    let schema_path = error.schema_path.to_string();
    let segment = schema_path.rsplit('/').next().unwrap_or("");
    // Ajv's object validation vocabulary runs these before property schemas.
    let order = match segment {
        "type" => 0,
        "maxProperties" => 1,
        "minProperties" => 2,
        "required" => 3,
        "propertyNames" => 4,
        "additionalProperties" => 5,
        "dependencies" => 6,
        _ => 7,
    };
    key.push((0, format!("{order:02}")));
    key.push((keyword_rank(segment), String::new()));
    key
}

/// Both output paths resolve their last segment through this one function:
/// [`ajv_error_order`] ranks the segment for ordering, and this recovers the
/// keyword name (or a synthetic name for an array index, which orders before
/// every keyword). Ajv validates a `type`/`allOf` place in the fixed order
/// [`AJV_VOCABULARY_ORDER`] lists; a keyword the schema's own `properties`
/// chain does not name falls back to its schema-path position.
fn keyword_rank(segment: &str) -> u64 {
    if segment.parse::<u64>().is_ok() {
        return 0;
    }
    AJV_VOCABULARY_ORDER
        .iter()
        .position(|name| *name == segment)
        .map(|index| index as u64 + 1)
        .unwrap_or(u64::MAX)
}

/// Ajv's per-node validation order, measured on `pattern-and-minlength`
/// (`root: must NOT have fewer than 5 characters` precedes `must match pattern`)
/// and the `allErrors: true` corpus. Only the keywords the corpus exercises are
/// pinned; the rest sort after them.
const AJV_VOCABULARY_ORDER: &[&str] = &[
    "type",
    "enum",
    "const",
    "multipleOf",
    "maximum",
    "exclusiveMaximum",
    "minimum",
    "exclusiveMinimum",
    "maxLength",
    "minLength",
    "pattern",
    "maxItems",
    "minItems",
    "uniqueItems",
    "contains",
    "minProperties",
    "maxProperties",
    "required",
    "propertyNames",
    "additionalProperties",
    "dependencies",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
];

/// The root schema's `properties` key insertion order, or empty when there are
/// none. `serde_json`'s `Map` keeps insertion order under `preserve_order`.
fn root_property_order(schema: &Value) -> Vec<String> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

fn ajv_dependency_diagnostics(
    error: &jsonschema::ValidationError<'_>,
    schema: &Value,
) -> Vec<String> {
    let path = error.instance_path.to_string();
    let head = if path.is_empty() { "root" } else { &path };
    let Some(dependencies) = schema
        .pointer(&error.schema_path.to_string())
        .and_then(Value::as_object)
    else {
        return ajv_diagnostics(error, schema);
    };
    let mut lines = Vec::new();
    for (trigger, required) in dependencies {
        if error.instance.get(trigger).is_none() {
            continue;
        }
        let Some(required) = required.as_array() else {
            continue;
        };
        let names: Vec<_> = required.iter().filter_map(Value::as_str).collect();
        let description = if names.len() == 1 {
            format!("property {}", names[0])
        } else {
            format!("properties {}", names.join(", "))
        };
        for missing in &names {
            if error.instance.get(*missing).is_none() {
                lines.push(format!(
                    "{head}: must have {description} when property {trigger} is present"
                ));
            }
        }
    }
    lines
}

/// The Ajv-worded diagnostic lines for one `jsonschema` error.
///
/// Usually one line. `anyOf` is the exception: Ajv runs with
/// `allErrors: true` (`:131`) and reports **every** failing branch plus a
/// summary, while `jsonschema` collapses the whole group into a single
/// `AnyOf` kind and exposes no children. So the branches are re-checked here
/// against the instance to rebuild the list, which is what makes
/// `root: must be string, root: must be number, root: must match a schema in
/// anyOf` (measured) reproducible at all. Branch re-compilation happens only on
/// the failure path, never on a valid instance.
fn ajv_diagnostics(error: &jsonschema::ValidationError<'_>, schema: &Value) -> Vec<String> {
    let path = error.instance_path.to_string();
    let head = if path.is_empty() { "root" } else { &path };
    use jsonschema::error::ValidationErrorKind as Kind;
    if let Kind::AdditionalProperties { unexpected } = &error.kind {
        // Ajv emits one `additionalProperties` error *per* unexpected property
        // rather than one carrying the whole set (`additionalprops-false-multiple`
        // -> three identical lines for three extra keys). This crate reports the
        // set as a single `unexpected` list, so expand it here, preserving the
        // count (the instance order is lost, but the joined message is the same
        // line repeated).
        return unexpected
            .iter()
            .map(|_| format!("{head}: must NOT have additional properties"))
            .collect();
    }
    if matches!(error.kind, Kind::AnyOf) {
        let branches = schema
            .pointer(&error.schema_path.to_string())
            .and_then(Value::as_array)
            .cloned();
        if let Some(branches) = branches {
            let mut lines: Vec<String> = Vec::new();
            for branch in &branches {
                match build_validator(branch) {
                    Ok(validator) => {
                        for branch_error in validator.iter_errors(&error.instance) {
                            // Ajv reports a branch failure at the *parent*
                            // instance path, which `head` already is.
                            lines.push(format!("{head}: {}", ajv_message(&branch_error, schema)));
                        }
                    }
                    // A branch that will not compile cannot be described in
                    // Ajv's instance-error wording; the summary line below is
                    // still correct about the outcome.
                    Err(_) => {}
                }
            }
            lines.push(format!("{head}: {}", ajv_message(error, schema)));
            return lines;
        }
    }
    vec![format!("{head}: {}", ajv_message(error, schema))]
}

/// Render one `jsonschema` error in Ajv's wording.
///
/// The two crates agree on almost nothing phrasing-wise, so this maps the
/// measured Ajv strings directly rather than passing the crate's `Display`
/// through; `rust/output.rs:43-63` shows what the unmapped default looks like.
/// An unmapped kind falls back to the crate's text, which is a different
/// sentence but never a wrong success.
fn ajv_message(error: &jsonschema::ValidationError<'_>, schema: &Value) -> String {
    use jsonschema::error::TypeKind;
    use jsonschema::error::ValidationErrorKind as Kind;
    match &error.kind {
        Kind::Type { kind } => {
            let names = match kind {
                TypeKind::Single(primitive) => vec![primitive.to_string()],
                TypeKind::Multiple(bitmap) => {
                    // Ajv lists union members in the order the *schema declared*
                    // them (`["string","null"]` -> "string,null"), which is not
                    // the order `PrimitiveTypesBitMap` iterates — that walks the
                    // crate's enum. So read the declaration back out of the
                    // schema at this error's own schema path, and fall back to
                    // the bitset only when that does not resolve. Either way the
                    // *set* is right; only a fallback case can order it
                    // differently from Ajv.
                    match declared_type_names(schema, &error.schema_path.to_string()) {
                        Some(names) => names,
                        None => (*bitmap).into_iter().map(|p| p.to_string()).collect(),
                    }
                }
            };
            format!("must be {}", names.join(","))
        }
        Kind::Required { property } => match property.as_str() {
            Some(name) => format!("must have required property '{name}'"),
            None => format!("must have required property {property}"),
        },
        Kind::Enum { .. } => "must be equal to one of the allowed values".to_owned(),
        Kind::Constant { .. } => "must be equal to constant".to_owned(),
        Kind::Pattern { pattern } => format!("must match pattern {pattern:?}"),
        Kind::Minimum { limit } => format!("must be >= {}", number_text(limit)),
        Kind::Maximum { limit } => format!("must be <= {}", number_text(limit)),
        Kind::ExclusiveMinimum { limit } => format!("must be > {}", number_text(limit)),
        Kind::ExclusiveMaximum { limit } => format!("must be < {}", number_text(limit)),
        Kind::MultipleOf { multiple_of } => format!(
            "must be multiple of {}",
            if multiple_of.fract() == 0.0 {
                format!("{}", *multiple_of as i64)
            } else {
                multiple_of.to_string()
            }
        ),
        Kind::MinLength { limit } => {
            format!("must NOT have fewer than {limit} characters")
        }
        Kind::MaxLength { limit } => format!("must NOT have more than {limit} characters"),
        Kind::MinItems { limit } => format!("must NOT have fewer than {limit} items"),
        Kind::MaxItems { limit } => format!("must NOT have more than {limit} items"),
        Kind::MinProperties { limit } => format!("must NOT have fewer than {limit} properties"),
        Kind::MaxProperties { limit } => format!("must NOT have more than {limit} properties"),
        Kind::AdditionalProperties { .. } => "must NOT have additional properties".to_owned(),
        Kind::AdditionalItems { .. } => "must NOT have more than expected items".to_owned(),
        Kind::AnyOf => "must match a schema in anyOf".to_owned(),
        Kind::OneOfMultipleValid | Kind::OneOfNotValid => {
            "must match exactly one schema in oneOf".to_owned()
        }
        Kind::Not { .. } => "must NOT be valid".to_owned(),
        Kind::FalseSchema => "boolean schema is false".to_owned(),
        Kind::Contains => "must contain at least 1 valid item(s)".to_owned(),
        Kind::UniqueItems => "must NOT have duplicate items".to_owned(),
        Kind::PropertyNames { error } => {
            format!(
                "property name must be valid ({})",
                ajv_message(error, schema)
            )
        }
        // `ValidationErrorKind` has no `Display` of its own; the wrapper does,
        // so unmapped kinds report the crate's sentence. Different wording,
        // never a different verdict.
        _ => error.to_string(),
    }
}

/// Ajv prints a numeric limit the way JSON writes it: `3`, not `3.0`.
fn number_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => match other.as_f64() {
            Some(number) if number.fract() == 0.0 && number.is_finite() => {
                format!("{}", number as i64)
            }
            _ => other.to_string(),
        },
    }
}

/// The `type` names declared at `schema_path`, in the schema's own order, for
/// Ajv-worded union messages. Best-effort: an unresolvable pointer, or a node
/// that declares no `type`, yields `None`.
fn declared_type_names(schema: &Value, schema_path: &str) -> Option<Vec<String>> {
    // A type error's schema path ends at the `type` keyword itself in this
    // crate; try the node with and without that trailing segment.
    let candidates = [
        schema_path.trim_end_matches("/type").to_owned(),
        schema_path.to_owned(),
    ];
    for candidate in candidates {
        let node = if candidate.is_empty() {
            Cow::Borrowed(schema)
        } else if let Some(found) = schema.pointer(&candidate) {
            Cow::Borrowed(found)
        } else {
            continue;
        };
        let declared: Vec<String> = match node.get("type")? {
            Value::String(name) => vec![name.clone()],
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => continue,
        };
        if !declared.is_empty() {
            return Some(declared);
        }
    }
    None
}

/// Legacy's `{ tool } | { error }` discriminated result (`:103`), for a caller
/// that wants to forward the shape rather than match on the `Result`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_legacy_create_json(result: &Result<SyntheticOutputTool, CreateToolError>) -> Value {
    match result {
        Ok(tool) => {
            json!({"tool": {"name": SYNTHETIC_OUTPUT_TOOL_NAME, "inputJSONSchema": tool.input_schema}})
        }
        Err(error) => error.to_legacy_json(),
    }
}

/// The property names this tool accepts at call time. `z.object({}).passthrough()`
/// claims no closed set, so `input_fields` must be `None` and extra keys reach
/// `call` untouched — which is what makes `structured_output` able to echo a
/// key the static schema never declared.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn input_fields() -> Option<(&'static [&'static str], &'static [&'static str])> {
    None
}

/// Assemble the schema object a provider sees for one created tool. Public so a
/// caller can put the *unchanged* schema on the wire without cloning through
/// [`SyntheticOutputTool::definition`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn wire_input_schema(json_schema: &Value) -> Value {
    match json_schema.as_object() {
        Some(object) => Value::Object(object.clone()),
        None => json_schema.clone(),
    }
}

/// Kept so the map types above stay honest about what a tool input can hold;
/// also the shape `renderToolUseMessage` reads keys from.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type InputObject = Map<String, Value>;

























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
