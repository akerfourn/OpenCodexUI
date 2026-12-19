# Voice dictation

Dictation is disabled by default. Its settings select a backend independently
from the conversation model. Recording is limited to two minutes. Recognized
text is appended to the draft, without submitting a turn or replacing selected
text. Cancellation and navigation invalidate pending results.

## Boundaries

- `opencodex-protocol` defines settings, model state, and transport DTOs.
- `opencodex-ui` captures microphone audio and owns the recording lifecycle.
- Electron restricts dictation requests to the main window. The Rust backend
  owns recording validation, model management, and the Codex adapter.
- The compatibility backends still use Electron's `DictationHostService` and
  the Codex adapter in `opencodex-core`.

Audio crosses IPC as base64-encoded mono PCM16 little-endian at 16 kHz. These
requests bypass the regular core request router. Audio is not written to disk
or application logs. The UI keeps the existing draft when a backend fails.

## Local inference

The Rust daemon spawns an isolated Rust process for each download or
transcription. The compatibility backends run Transformers.js in an Electron
utility process. Both use the same unpacked ONNX Runtime library and Whisper
weights, with up to four CPU compute threads. A standalone daemon can use the
library beside its executable or accept its absolute path on startup.
Signed macOS builds include a microphone usage description and the
[audio-input entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.security.device.audio-input)
for the application and its helpers.

The fixed catalogue offers multilingual, quantized Whisper Tiny, Base, and
Small. Installation is explicit, under `<userData>/dictation/model`. A new
download removes the previous model first. Failed or cancelled downloads leave
no usable installation. A completion marker is written only after model
loading succeeds.

Model repository revisions and weight SHA-256 hashes are pinned in
`packages/opencodex-protocol/src/dictationModels.json`. Both backends recognize
the same `<userData>/dictation/installed.json` marker. Inference reads its
weights from the installed model directory and works offline. The child exits
after each operation, releasing the model files and memory.

## Experimental Codex adapter

Each recording uses a disposable app-server process for the conversation's
explicit source. The adapter creates an ephemeral thread, requests the v2
WebSocket transcription mode, and appends 24 kHz audio. It waits for the
`thread/realtime/started` notification, not just the request acknowledgement.
Only finalized user transcripts are accepted. Unexpected agent turns or tool
requests stop the isolated session.

This mode depends on the installed Codex version and its authentication.
In particular, Codex 0.155.1 rejected transcription startup with simulated
ChatGPT authentication, requiring API-key authentication. This is not proof of
availability for a real account. There is no credential extraction, direct
HTTP transcription call, or automatic paid-API fallback in this integration.

The experimental RPC has no explicit input-commit operation. The adapter adds
trailing silence and waits for finalized transcripts followed by a quiet
interval. Late segments can still be missed; this backend is not guaranteed to
match the completeness or availability of the local backend. It should be
revisited when Codex provides a stable, bounded transcription operation.

## Validation

Tests cover cancellation, late microphone permission, late transcripts,
backend failures, payload limits, single-model replacement, and asynchronous
Codex startup errors without network calls. For a native-runtime smoke test,
build the application and exercise the packaged worker with a temporary model
directory and a public audio fixture. Never use private audio in fixtures.
