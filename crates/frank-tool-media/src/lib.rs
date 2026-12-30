//! The media tools: `generate_image` (an openai-images row) and `tts` (an openai-speech row).
//! The caller resolves the model row, the timeout, the scratch directory, the sandbox, the tool
//! allowlist and the index refusal, and passes them in; registering the tools is composition's job.

pub mod media;
