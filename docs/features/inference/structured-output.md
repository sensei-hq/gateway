# Structured output (gh#239)

A request may carry a `response_format`: a JSON Schema the reply must
satisfy, or `JsonObject`, meaning the reply must be one JSON object.
The gateway validates the reply against that contract before returning
it; a reply the provider billed but that does not conform is rejected
with a typed error the caller can charge for (behaviour per provider
below).

## Provider dialect matrix (gh#239 S0)

Probed with one reference verdict schema through the real adapters
(`crates/cloud-providers/tests/structured_output_live.rs`). A row is
only marked verified after a live run with that provider's key and
model id from the environment.

| Provider | Dialect probed | Result |
|---|---|---|
| OpenAI | `response_format` `json_schema` with `strict: true` | unverified — no key at probe time |
| Anthropic | `output_config.format` | unverified — no key at probe time; probe runs after gh#239 S8 |
| Gemini | `generationConfig.responseSchema` | unverified — no key at probe time |
| Gemini | `generationConfig.responseJsonSchema` | unverified — no key at probe time |
| Gemini | `JsonObject` (mime type only) with an array-inviting prompt | unverified — no key at probe time |

Pre-committed decision rules (so the build does not stall on the
result):

- Gemini `responseJsonSchema` accepts the reference schema → gh#239
  S9 switches the field.
- It does not, and `responseSchema` does → S9 keeps `responseSchema`;
  Gemini needs the schema inside its OpenAPI subset.
- Neither accepts it → stop and propose a typed `Unsupported` for
  `JsonSchema` on Gemini instead.
- A key is missing → that row stays "unverified", the Gemini wire
  stays as shipped, and gh#239 is not closed for that provider until
  the row is filled.
