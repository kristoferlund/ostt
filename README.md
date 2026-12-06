<p align="center">
  <img src="./ostt.png" width="160" alt="OSTT logo" />
</p>

<p align="center">
  <strong>Open source voice-to-text for Linux and macOS</strong>
</p>

<p align="center">
  <a href="https://github.com/kristoferlund/ostt/stargazers"><img src="https://img.shields.io/github/stars/kristoferlund/ostt?style=flat&color=yellow" alt="Stars"></a>
  <a href="https://github.com/kristoferlund/ostt/commits/main"><img src="https://img.shields.io/github/last-commit/kristoferlund/ostt?style=flat" alt="Last Commit"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/kristoferlund/ostt?style=flat" alt="License"></a>
</p>

<p align="center">
  <a href="#features">Features</a> •
  <a href="#install">Install</a> •
  <a href="#quick-start">Quick Start</a> •
  <a href="#processing">Processing</a> •
  <a href="https://ostt.ai">Docs</a>
</p>

---

OSTT is a terminal-native speech-to-text tool. Record from a hotkey, transcribe with local Parakeet, Whisper, Moonshine, and Voxtral models or your chosen cloud provider, then send the result to your clipboard, a file, stdout, an AI prompt, or any shell command. Local transcription runs offline and supports GPU acceleration through Metal on macOS and CUDA or Vulkan on Linux.

OSTT is built for people who treat the terminal as a normal place for voice input to land. It does not assume one vendor, one subscription, or one app-specific workflow: use offline local models, bring your own API key for OpenAI, Deepgram, Groq, DeepInfra, AssemblyAI, Berget, ElevenLabs, or Mistral, and retry the same recording with another model when needed. Voice becomes text that can move through the same tools as everything else.

> [!TIP]
> Bind `Alt+Space` to `ostt launch -c` for a global hotkey popup. Press once to start recording, press again to stop and transcribe. Use `Alt+Ctrl+Space` with `ostt launch -c -p` for a popup with an action picker.

<video src="https://github.com/user-attachments/assets/8df8afb8-04f6-44d7-8cf3-8e40c4816d40" controls width="600">
  Your browser does not support the video tag.
</video>

## Features

- **Linux-first voice input** - Global hotkey setup for Omarchy/Hyprland, GNOME, KDE, and other Linux desktops, with macOS support too.
- **Provider choice** - Bring your own API key and switch between OpenAI, Deepgram, Groq, DeepInfra, AssemblyAI, Berget, ElevenLabs, Mistral, and local Parakeet, Whisper, Moonshine, and Voxtral models.
- **Model-scoped params** - Tune supported provider/model request params persistently or per run with `--param key=value`.
- **Local transcription models** - Download curated Parakeet, Whisper, Moonshine, and Voxtral models (including streaming models and [Klang Pianissimo for Swedish and Danish](https://ostt.ai/guide/pianissimo)), or add custom Hugging Face/direct model files for offline transcription.
- **Terminal-native workflow** - Use stdout, clipboard, files, aliases, shell completions, logs, and pipes.
- **Scriptable post-processing** - Transform transcripts with AI prompts or bash commands using `ostt -p` and `ostt process`.
- **Retry without re-recording** - Save recordings locally, then re-transcribe them with a different provider or model.
- **File transcription and replay** - Transcribe existing audio files and replay saved recordings from history.
- **Keywords and custom vocabulary** - Improve recognition for names, technical terms, and project-specific language.
- **Open source, no subscription** - Public code, local configuration, and no vendor lock-in beyond the providers you choose.

## Documentation

Full documentation is available at **https://ostt.ai**.

Start here:

- [Getting Started](https://ostt.ai/guide/getting-started)
- [Installation](https://ostt.ai/guide/installation)
- [Commands](https://ostt.ai/guide/commands)
- [Processing Actions](https://ostt.ai/guide/processing)
- [Configuration](https://ostt.ai/guide/configuration)
- [Why OSTT?](https://ostt.ai/guide/why-ostt)
- Platform setup: [macOS](https://ostt.ai/guide/platforms/macos), [Omarchy / Hyprland](https://ostt.ai/guide/platforms/hyprland) (and the [OSTT Dictation Omarchy plugin](https://github.com/kristoferlund/ostt-omarchy-dictate)), [GNOME](https://ostt.ai/guide/platforms/gnome), [KDE Plasma](https://ostt.ai/guide/platforms/kde)
- [Providers and Models](https://ostt.ai/reference/providers)

## Install

```bash
curl -fsSL https://ostt.ai/install | bash
```

The installer detects your platform, installs supported runtime dependencies, downloads the latest release, verifies its checksum, and installs the `ostt` CLI.

If you prefer platform package managers, see the docs for Homebrew, AUR, `.deb`, and `.rpm` options.

## Quick Start

```bash
ostt model          # Choose a local or cloud transcription model
ostt auth           # Save cloud provider credentials (cloud models only)
ostt                # Record, transcribe, print to stdout
ostt -c             # Record, transcribe, copy to clipboard
ostt -m deepgram/nova-3 -c
ostt -m parakeet/parakeet-ultra -c
ostt -m whisper/turbo --param language=sv -c
ostt launch -c      # Popup workflow for global hotkeys
```

By default, press `Enter` to stop and transcribe, `Space` to pause/resume, and `Esc`, `q`, or `Ctrl+C` to cancel.

## Processing

Processing actions transform transcriptions after recording or from history.

```bash
ostt -p clean -c              # Record, transcribe, clean, copy
ostt launch -c -p clean       # Popup hotkey workflow with processing
ostt process                  # Process most recent history item, show picker
ostt process clean            # Process most recent history item with clean action
ostt process 3 clean -c       # Process history item #3 with clean action
ostt process clean --attach screen.png  # Send an image to the AI action too
echo "some text" | ostt process - clean  # Process text from stdin, not history
ostt process list             # List configured actions
ostt agent list               # List the agents AI actions can run
```

Actions are configured in `~/.config/ostt/ostt.toml` and can run either bash commands or AI agents (Claude Code, Codex, OpenCode, Gemini CLI and others; `ostt agent list` shows them). Agents run with their tools switched off, in an empty working directory. `[process.agents.<id>]` adds an agent or replaces a built-in one; the built-in ones are in [`src/config/agents.toml`](src/config/agents.toml). See [Processing Actions](https://ostt.ai/guide/processing) for examples.

If an action fails while recording, transcribing or retrying, the unprocessed transcription is output instead, so the words are not lost.

### Scripting

Other programs can rely on:

- **Exit status:** 0 on success; 3 when `record`, `transcribe` or `retry` output the unprocessed transcription because processing failed; 2 when the command line cannot be parsed; 1 for any other failure. `ostt launch` exits 0 once the popup is open.
- **Errors** on stderr:
  - Without `--format json` or `--format jsonl`: starts with `Error: ` and is followed by the causes (`Caused by:`); a command line that cannot be parsed starts with `error: ` instead.
  - With `--format json` or `--format jsonl`: one JSON object on stderr, `{"error": {"kind": "...", "message": "...", "causes": [...]}}`, where `kind` is one of `no_model_selected`, `model_not_found`, `model_not_downloaded`, `missing_api_key`, `audio_file_not_found`, `audio_device`, `provider_error`, `process_failed`, `streaming_not_supported`, `daemon_busy`, `invalid_arguments`, or `other`.
- **JSON lists** with `--format json`, an empty list when there is nothing to list. `streaming` means the model supports `ostt transcribe - --stream`, and is always `false` for cloud and external models:
  - `ostt process list`: `id`, `name`, `description`, `images` (whether `--attach` works with the action), `prompt_in_args`, and `error` when the action's agent is unknown or not valid.
  - `ostt agent list`: `id`, `name`, `installed`, `path`, `images`, `prompt_in_args`, `builtin`; an agent defined but not valid has `id`, `name` and `error`.
  - `ostt model list`: `provider`, `model`, `name`, `installed`, `active`, `local`, `streaming`, `description`, `languages` (`["multi"]` for multilingual, or `null` if unknown), `size_mb`, `category`, `group_id`, `recommended_hardware` (`installed`, `size_mb`, `category`, `group_id` and `recommended_hardware` are `null` for cloud and external models).
  - `ostt model current`: `model`, `provider`, `model_id`, `local`, `streaming`; exits non-zero when no model is selected.
- **JSONL model download progress** with `ostt model local download <id> --format jsonl`: prints one JSON object per line on stdout (`{"event": "progress", "bytes", "total"}` throttled to at most ~10/s with `total: null` if `Content-Length` is unknown, `{"event": "verifying"}` when verifying a checksum, and `{"event": "done", "model", "path"}`) instead of the stderr progress line. Errors follow the JSON error format on stderr.
- **JSON transcription results** with `--format json` on `ostt transcribe`, `ostt retry` and `ostt record`: prints one JSON object on stdout with `text` (delivered text), `raw_text` (after replace rules, before processing), `model`, `provider`, `model_id`, `history_id` (`null` if history could not be saved), `process` (`null` when no action ran — including empty transcripts or a cancelled action — or `{action, status, error}` where `status` is `"ok"` or `"failed"`), and `timing` (`{transcription_ms, process_ms}`). Combining `--format json` with `-c`, `--paste` or `-o` still delivers the text there and prints the JSON on stdout. When processing fails, `text` equals `raw_text`, `process.status` is `"failed"`, and ostt exits 3. Combining `--format json` with `-p` without an action exits 2. `record --format json` prints the JSON after the TUI closes, exits 0 with empty stdout when the recording or its transcription is cancelled, or the recording is too short to save, and closes without waiting for a keypress on errors (exiting 1 on setup, audio or transcription failure, or 3 on processing failure).
- **Audio on stdin** with `ostt transcribe -`: reads encoded audio (WAV, MP3, OGG, FLAC, M4A, MP4, WebM, or any format your provider reads) into a private temporary file in OSTT's runtime directory and deletes it once transcription finishes. Pass `--input-format s16le` (with optional `--sample-rate <HZ>`, default `16000`, mono; also accepted for raw PCM files) to wrap raw signed 16-bit little-endian PCM into WAV automatically. For local models, stdin/PCM inputs that are not already 16 kHz mono 16-bit PCM WAV are converted first. Works with `-p <ACTION>`, `--format json`, `-c`, `--paste` and `-o`; combining `-` with `-p` without an action exits 2. With a local model, audio in any other format (from stdin or a file) is converted to 16 kHz mono WAV first; see [Audio formats](#audio-formats).
- **Streaming transcription** with `ostt transcribe - --stream --format jsonl` (`--stream` requires `-` and `--format jsonl`): reads 16 kHz mono signed 16-bit little-endian (`s16le`) PCM from stdin and prints one flushed JSON object per line on stdout:
  - `{"event": "partial", "committed": "...", "tentative": "..."}` while audio arrives. Each partial is a snapshot of the whole text so far, not a delta, and never repeats the previous one. Partials can be skipped (a reader that falls behind gets the latest) or absent altogether, and they are the model's raw text: `[text.replace]` applies to `final` only.
  - `{"event": "final", ...}` once, with the fields of `transcribe --format json` plus `"event": "final"`. `timing.transcription_ms` is the time from the end of audio to the final text, not the length of the recording.
  - The audio ends at EOF on stdin or, while audio is arriving, with the first Ctrl-C (SIGINT), SIGTERM or SIGHUP; ostt then still prints `final`, saves it to history and runs the action. A second signal, or a signal while the stream opens, before any audio has arrived or while the final text is being made, ends ostt at once without `final` or history. A dangling odd byte at the end is dropped. If the reader of stdout goes away, ostt exits 0 quietly.
  - Processing actions (`-p <ACTION>`) run on the final text only. With `-c`, `--paste` or `-o` the final text is also delivered there; if that delivery fails, `final` is not printed and ostt exits 1.
  - Uses the running local daemon when it holds the model, and loads the model in-process otherwise. Fails with error kind `streaming_not_supported` when the selected model cannot stream, and `daemon_busy` when the daemon's model is in use. A stream holds the daemon's model until it ends, and other work does not wait for it: while a stream runs, any transcription that would use the daemon (`ostt transcribe <file>`, `retry`, `record`, hotkey dictation) fails at once with `daemon_busy`. The daemon ends a stream that sends no audio for 30 seconds.
- **`ostt paste`:** reads text from stdin and pastes into the focused app using `[output.paste]`, letting integrations check window focus before pasting.
- **`ostt agent models <id>`:** the models an agent offers, one per line; nothing for an agent with no list, and an error when its models command fails.

## Common Commands

```bash
ostt                         # Record audio, print transcription
ostt -c                      # Record audio, copy transcription
ostt -o notes.txt            # Record audio, write transcription to file
ostt -m openai/whisper-1     # Override model for this run
ostt --param language=sv -c  # Override a transcription param for this run
ostt launch -c               # Open popup recorder
ostt transcribe file.mp3 -m deepinfra/openai/whisper-large-v3
ostt retry 2 -m groq/whisper-large-v3 -c
ostt replay                  # Play most recent recording
ostt model                   # Choose a local or cloud transcription model
ostt model params whisper/turbo  # List supported params for a model
ostt history                 # Browse transcription history
ostt keyword                 # Manage transcription keywords
ostt config                  # Open config file
ostt config list-devices     # List audio input devices
ostt logs                    # View recent logs
ostt completions zsh         # Generate shell completions
ostt completions install bash    # Install completions system-wide
ostt --version               # Show version
ostt --help                  # Show help
```

Common aliases: `r` for `record`, `t` for `transcribe`, `l` for `launch`, `p` for `process`, `d` for `daemon`, `a` for `auth`, `h` for `history`, `k` for `keyword`, `c` for `config`, and `rp` for `replay`.

## Providers

OSTT is bring-your-own-API-key and supports OpenAI, Deepgram, DeepInfra, Groq, AssemblyAI, Berget, ElevenLabs, and Mistral transcription models.

Run `ostt auth` to select your provider/model and save credentials securely.

Run `ostt model` to switch between **Local**, **Local Streaming**, and **Cloud** models. The model screen can download curated models, activate downloaded models, start or stop the local daemon (offering to start it when you activate a streaming model), delete local model files, and add custom models from Hugging Face model pages or direct `.gguf` / `ggml-*.bin` URLs (Whisper, Parakeet, Moonshine, and Voxtral). See [Local Models](https://ostt.ai/guide/local-models) for details.

Per-provider and per-model params are configured under `[provider.params]` and `[provider."model".params]`, or passed per run with `--param key=value`. See [Providers and Models](https://ostt.ai/reference/providers) and [Configuration](https://ostt.ai/guide/configuration) for supported params.

For example, OpenAI's recommended file-transcription model takes plural language hints and native keywords:

```sh
ostt transcribe audio.wav -m openai/gpt-transcribe --param languages=en,fr --param keywords=OSTT,OpenCode
ostt model params openai/gpt-transcribe
```

### Local Klang Pianissimo (Swedish and Danish)

[Klang AI](https://klang.ai/)'s Pianissimo models are approximately 600M-parameter Parakeet v3 fine-tunes trained specifically for Swedish and Danish speech, with punctuation and capitalization. OSTT's curated Q8_0 GGUF files are 706 MiB each, run offline on CPU or GPU, and need no Python runtime or API key.

| Language | Model ID | Klang's model page | Hugging Face | GGUF downloads |
| --- | --- | --- | --- | --- |
| Swedish | `parakeet/pianissimo-sv` | [Pianissimo for Swedish](https://klang.ai/pianissimo-sv/) | [Model card](https://huggingface.co/KlangAI/pianissimo-sv) | [GGUF](https://huggingface.co/KlangAI/pianissimo-sv-gguf) |
| Danish | `parakeet/pianissimo-da` | [Pianissimo for Danish](https://klang.ai/pianissimo-da/) | [Model card](https://huggingface.co/KlangAI/pianissimo-da) | [GGUF](https://huggingface.co/KlangAI/pianissimo-da-gguf) |

Klang releases both under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). Use `ostt model` to download them. Their GGUF instructions require `language=sv` or `language=da`; local Parakeet language settings require OSTT 0.0.35 or newer. See [Pianissimo setup](https://ostt.ai/guide/pianissimo#set-up-local-transcription) for commands, saved settings, compatibility checks, attributed accuracy reports, and OSTT-specific limitations.

### Berget Pianissimo (Swedish)

Select `berget/klang/pianissimo` with `ostt model`, or transcribe a file:

```bash
ostt transcribe audio.mp3 --model berget/klang/pianissimo
```

This is [Klang's Swedish Pianissimo](https://klang.ai/pianissimo-sv/) ([KlangAI/pianissimo-sv](https://huggingface.co/KlangAI/pianissimo-sv)), served through [Berget's realtime WebSocket API](https://api.berget.ai/#tag/audio/GET/v1/realtime). It is separate from the local Swedish and Danish GGUF models above. OSTT converts the recording to 24 kHz mono PCM, sends it as one turn, and returns the final transcript.

Transcription starts **after recording stops**. OSTT does not send microphone audio or display partial transcripts during recording. See the [Pianissimo overview](https://ostt.ai/lp/klang-pianissimo-svenska) and [Berget reference](https://ostt.ai/reference/providers/berget#pianissimo-params) for setup and limitations.

Supported params are `language` (default `sv`) and positive `chunk_seconds` (default `3`, the server's target segment length). For example:

```toml
[berget."klang/pianissimo".params]
language = "sv"
chunk_seconds = 3
```

Berget's Pianissimo route does not support keyword boosting, prompts, or temperature. OSTT does not send saved keywords to it. Unsupported params in its own config section are ignored with a log warning; in `[berget.params]` or `--param` they are rejected. Keep Whisper-specific params in model-specific sections rather than `[berget.params]` when switching between these models.

## Audio formats

OSTT reads and writes audio itself, so it needs no ffmpeg for everyday use.

- **Reading** (`ostt transcribe <file>`, `ostt transcribe -`): WAV, AIFF, CAF, MP3, MP2, FLAC, Ogg Vorbis, Opus (`.ogg`, `.opus`, WebM), M4A/MP4/MOV with AAC or ALAC, Matroska, and ADTS AAC. Cloud models receive the file as it is. Local models and Berget realtime get it decoded and resampled.
- **Recording** (`output_format`): OSTT encodes Ogg Opus (`libopus`, the default: `libopus -b:a 24k -ar 16000`), FLAC (`flac`) and WAV (`pcm_s16le`), with the options `-ar`, `-b:a` and `-ac 1`.
- **ffmpeg, if installed**, adds everything else: other input formats such as AMR, WMA and Speex, and other recording codecs or options such as `mp3 -ab 16k -ar 12000`. Without ffmpeg, OSTT records Ogg Opus in place of a codec it cannot encode and logs a warning.

## Platform Setup

Suggested default keybindings:

| Hotkey | Command | Action |
| --- | --- | --- |
| `Alt+Space` | `ostt launch -c` | Popup recorder, clipboard output |
| `Alt+Ctrl+Space` | `ostt launch -c -p` | Popup with action picker |

Platform-specific setup notes are available in the docs:

- [macOS](https://ostt.ai/guide/platforms/macos)
- [Omarchy / Hyprland](https://ostt.ai/guide/platforms/hyprland)
- [GNOME](https://ostt.ai/guide/platforms/gnome)
- [KDE Plasma](https://ostt.ai/guide/platforms/kde)

## Development

```bash
git clone https://github.com/kristoferlund/ostt.git
cd ostt
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

Release builds use the dist profile:

```bash
cargo build --profile dist --locked
```

### Contributing

Contributions are welcome, but **opening an issue before starting implementation
and before submitting a pull request is required**, except for small, clearly
scoped bug fixes and minor documentation corrections.

For features, behavior changes, refactors, new providers or models, and build or
packaging changes, open an issue—or join an existing one—and wait for a maintainer
to agree on the scope and approach before coding. Opening an issue alone does
not mean the proposed change is accepted.

Pull requests must link the relevant issue, or explain why the small-change
exception applies. Non-exempt pull requests that bypass this process may be
closed without review.

See [CONTRIBUTING.md](CONTRIBUTING.md) for the workflow and testing requirements.

## Contributors

<!-- readme: collaborators,contributors -start -->
<table>
	<tbody>
		<tr>
            <td align="center">
                <a href="https://github.com/kristoferlund">
                    <img src="https://avatars.githubusercontent.com/u/9698363?v=4" width="100;" alt="kristoferlund"/>
                    <br />
                    <sub><b>Kristofer</b></sub>
                </a>
            </td>
            <td align="center">
                <a href="https://github.com/claw-fmckl">
                    <img src="https://avatars.githubusercontent.com/u/260451250?v=4" width="100;" alt="claw-fmckl"/>
                    <br />
                    <sub><b>Kristofer Claw</b></sub>
                </a>
            </td>
            <td align="center">
                <a href="https://github.com/andrepadez">
                    <img src="https://avatars.githubusercontent.com/u/1013997?v=4" width="100;" alt="andrepadez"/>
                    <br />
                    <sub><b>Pastilhas</b></sub>
                </a>
            </td>
            <td align="center">
                <a href="https://github.com/kristofernoaccess">
                    <img src="https://avatars.githubusercontent.com/u/46928173?v=4" width="100;" alt="kristofernoaccess"/>
                    <br />
                    <sub><b>kristofernoaccess</b></sub>
                </a>
            </td>
            <td align="center">
                <a href="https://github.com/axo-bot">
                    <img src="https://avatars.githubusercontent.com/u/142847116?v=4" width="100;" alt="axo-bot"/>
                    <br />
                    <sub><b>axo bot</b></sub>
                </a>
            </td>
		</tr>
	<tbody>
</table>
<!-- readme: collaborators,contributors -end -->

## License

MIT
