# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `ostt transcribe --save-recording` keeps a copy of the audio with OSTT's recordings, where `ostt retry` and `ostt replay` find it. It is for apps that record audio themselves, such as the dictation plugins: until now `ostt retry` picked an older recording than the one on top in `ostt history`. It works for files, stdin and `--stream`, and the audio is kept even if the model then fails to transcribe it.
- `ostt process add <id> [file]` adds a processing action to `ostt.toml` from TOML or JSON in a file or on stdin, and `--replace` changes one that exists. The rest of the file stays as it is, and nothing is written if the action would not work. `ostt process show <id>` prints an action as JSON. With these, the dictation plugins no longer edit `ostt.toml` themselves. An action called `add`, `show` or `help` now has to be run with `ostt process 1 add`.

### Changed

- `ostt retry` converts a recording that the local model cannot read, as `ostt transcribe` does. Retrying a recording made for a cloud model with a local model no longer fails.

### Fixed

- `ostt transcribe - --stream` reads the audio while the model is still loading. Before, a microphone writing to it stalled once the pipe was full, after about two seconds, and the dictation plugin for Omarchy could lose the end of a dictation.
- Saving a recording as Ogg Opus, the default for cloud models since 0.0.38, no longer crashes and loses the recording at some lengths.
- `output_format = "flac"` saves recordings from microphones above 96 kHz, at 96 kHz, instead of failing.
- Changes to keywords, the selected model and API keys made by several `ostt` processes at the same time are all kept.
- `ostt keyword add` and `remove` ignore spaces around a word, as the saved list does, so they no longer add a duplicate or fail to find it.
- Adding or removing a keyword keeps the comments and layout of the `keywords` list in `ostt.toml`.
- Empty or relative `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_STATE_HOME` are ignored, as the XDG specification says, instead of putting OSTT's files in the current folder.
- `ostt history show 0`, `ostt history copy 0` and `ostt process 0` report that there is no such entry instead of using the latest one.
- `ostt auth list` and `ostt auth status` print providers in alphabetical order instead of a random one.
- `ostt auth login` and `ostt auth logout` fail with an error when there is no terminal to ask in, instead of doing nothing and reporting success.
- `ostt replace` keeps rules that were added to `ostt.toml` while it was open.
- `ostt auth logout` keeps a model of another provider that was selected while it waited for confirmation.
- `ostt auth` no longer hides an error, and reports success, because its message contains the word "cancelled".
- `-c`, `--paste`, `-o` and `-p` also work before `ostt transcribe` and `ostt retry`, and the first three before `ostt process`. They were silently ignored there.
- Replace rules that start or end with a sign or space also match directly next to a word, such as `.net` in `asp.net` or `" comma"` in `hello comma`. A rule for a lone sign, such as `"-"`, now also matches inside `well-known`.
- A recording that cannot be saved in the configured `output_format`, for example because ffmpeg rejects its options, is kept and transcribed as 16 kHz WAV instead of being lost. The log says why.

## 0.0.40 - 2026-12-08

### Added

- Cohere Transcribe 2 and Nano run locally with transcribe.cpp 0.6.0. Both detect 14 languages and accept `--param transcript_style=clean` or `verbatim` for batch transcription.

## 0.0.39 - 2026-12-07

### Security

- serde_json 1.0.157 fixes a stack overflow on crafted JSON ([RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650.html)) and unvalidated `RawValue` content ([RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649.html)). OSTT parses JSON from cloud providers, the local daemon and its own files.

## 0.0.38 - 2026-12-07

### Added

- `ostt transcribe`, `ostt retry` and `ostt record` accept `--format json` and print a JSON object with `text`, `raw_text`, `model`, `provider`, `model_id`, `history_id`, `process` (`null` or `{action, status, error}`) and `timing` (`{transcription_ms, process_ms}`). With `-c`, `--paste` or `-o`, the text is still delivered there and the JSON is printed on stdout. Combining `--format json` with the interactive action picker (`-p` without an action) exits with status 2.
- Commands invoked with `--format json` or `--format jsonl` print structured JSON errors on stderr (`{"error": {"kind", "message", "causes"}}`) with stable `kind` values (`no_model_selected`, `model_not_found`, `model_not_downloaded`, `missing_api_key`, `audio_file_not_found`, `audio_device`, `provider_error`, `process_failed`, `streaming_not_supported`, `daemon_busy`, `invalid_arguments`, `other`), leaving human-mode stderr unchanged.
- `ostt model list --format json` now includes full catalog metadata for every entry: `local`, `streaming` (whether the model supports `ostt transcribe - --stream`; always `false` for cloud and external models), `description`, `languages` (`["multi"]` for multilingual, or `null` if unknown), `size_mb`, `category`, `group_id` and `recommended_hardware` (`size_mb`, `category`, `group_id` and `recommended_hardware` are `null` for cloud and external models). `ostt model current --format json` also includes `streaming`.
- `ostt model local download <id> --format jsonl` streams structured progress events on stdout (`progress`, `verifying`, `done`) instead of the stderr progress line, throttled to at most ~10 progress events per second.
- `ostt transcribe -` reads audio from stdin into a private temporary file in OSTT's runtime directory and deletes it after transcription. `--input-format s16le` (with optional `--sample-rate <HZ>`, default `16000`, mono; also accepted for raw PCM files) wraps raw signed 16-bit little-endian PCM into WAV, converts stdin/PCM inputs that are not 16 kHz mono 16-bit WAV for local models, and works with `-p <ACTION>`, `--format json` and all output options.
- `ostt transcribe <file>` with a local model now converts audio files in other formats (MP3, OGG, 48 kHz WAV, …) to 16 kHz mono WAV, instead of failing with "Local transcription requires WAV audio".
- `ostt transcribe - --stream --format jsonl` streams 16 kHz mono `s16le` PCM from stdin through a streaming-capable local model (using the running local daemon when it holds the model, in-process otherwise) and prints flushed JSONL events on stdout: `partial` (`committed`, `tentative`: cumulative, de-duplicated raw snapshots that a slow reader may skip) and one `final` (the structured transcription result plus `event`, with `transcription_ms` measured from the end of audio). The audio ends at EOF or the first SIGINT/SIGTERM/SIGHUP while audio arrives, after which the final is still printed and saved; a second signal, or one while the stream opens, before any audio or while the final is made, aborts. Processing actions (`-p <ACTION>`) and `[text.replace]` apply to the final text only; `final` is not printed when explicit `-o`/`-c`/`--paste` delivery fails. Models without streaming support fail with `streaming_not_supported`. The local daemon refuses work that would wait behind a stream, and a stream while its model is busy, with `daemon_busy` instead of queueing, and ends a stream that sends no audio for 30 seconds.
- Local `moonshine` (Moonshine / Moonshine Streaming) and `voxtral` (Voxtral Realtime) providers, backed by `transcribe.cpp`, for both batch and streaming transcription.
- The `ostt model` TUI has three tabs, `Local`, `Local Streaming` and `Cloud` (`←`/`→` or click to switch). Activating a streaming model while the local daemon is off offers to start it.

### Changed

- OSTT no longer needs ffmpeg. It reads WAV, AIFF, CAF, MP3, FLAC, Ogg Vorbis, Opus (Ogg, WebM), M4A/MP4/MOV (AAC, ALAC) and Matroska itself, for local models and Berget realtime, and saves recordings as Ogg Opus, FLAC or WAV itself. When ffmpeg is installed, OSTT still uses it for other input formats (such as AMR, WMA and Speex) and for other recording codecs and options. The `.deb`, `.rpm` and Homebrew packages no longer depend on ffmpeg; `.deb` and `.rpm` suggest it. The binary grows by about 1.8 MB.
- Recordings for cloud models are saved as Ogg Opus at 24 kbit/s, 16 kHz (`output_format = "libopus -b:a 24k -ar 16000"`) instead of MP3 at 16 kbit/s, 12 kHz, for new configs and configs without `[audio] output_format`. A config that sets an MP3 or other ffmpeg-only format keeps it while ffmpeg is installed; without ffmpeg, OSTT records Ogg Opus instead and logs a warning. `ostt record` no longer fails up front when ffmpeg is missing.
- Local models run on `transcribe.cpp` 0.4.2 (was 0.4.0). Model weights are memory-mapped instead of copied into memory, Parakeet models drop a padding frame before the encoder, and Whisper's keyword prompt is a plain comma-separated list instead of `Glossary: …`.
- `ostt model local remove <provider>/<id>` checks the provider: `whisper/<parakeet-id>` now fails with an error naming the model's provider instead of deleting the Parakeet model. A bare `<id>` works as before.
- In `ostt model`, a custom model's ID only has to differ from other local models' IDs, so it may now match a cloud model or an `[http.<name>]` or `[command.<name>]` profile.
- Message dialogs in `ostt model` wrap their text to the terminal width, left-aligned.
- `ostt --help` lists fewer, shorter examples and points to `ostt <command> --help` and https://ostt.ai. The examples for `transcribe`, `launch`, `daemon` and `completions` moved to the end of their own `--help`.
- Network error messages no longer include the request URL, which can carry an API key or a signed token. Provider error bodies, which some error messages leave out, are written to the log.

### Fixed

- Moonshine Streaming models no longer crash ostt, or the local daemon, on audio longer than 82 seconds. A longer recording or file is transcribed in chunks split at pauses, and a stream starts a new segment at a pause about every 30 seconds, which also keeps long streams fast and their partials cumulative.
- Shell completions no longer suggest hidden internal subcommands, such as `daemon run` and its options, and complete file paths for `-o`/`--output`.
- A model download that is killed no longer leaves its partial file in the models directory: the next download removes it. Downloads are written to a private (0600) temporary file.
- OSTT's full-screen views (`ostt model`, recording, history and the others) look right in macOS Terminal.app before macOS 26 and other terminals without 24-bit color. They drew dimmed text and stray green backgrounds there; they now use the nearest of the 256 or 16 colors the terminal has (ratcn 0.1.1). Set `COLORTERM=truecolor` to force 24-bit color.
- Piping ostt into a command that stops reading early, such as `ostt daemon status | head -1`, no longer ends with a "failed printing to stdout: Broken pipe" panic. ostt now exits quietly with status 0.
- When the OSTT data directory is nested so deeply that the daemon's socket path is too long for a Unix socket (about 104 bytes on macOS, 108 on Linux), `ostt daemon start` now says so and names the path, instead of failing with "path must be shorter than SUN_LEN" or timing out. The daemon also checks this before it loads the model.

## 0.0.37 - 2026-12-02

### Added

- `ostt process - ACTION` processes text read from stdin instead of a history entry, e.g. `echo "some text" | ostt process - clean`. Integrations that transcribe and then process, such as the Omarchy dictation plugin, use it to process exactly the text they have, even if another transcription is saved in between.

### Fixed

- The background daemon no longer restarts every few seconds while a cloud model is selected. Its service started it, it failed because there was no local model to load, and the service started it again. It now exits cleanly and stays stopped. Choosing a local model later starts it again on the next transcription.
- `ostt completions install zsh` writes to `/usr/local/share/zsh/site-functions` on Linux too, not `/usr/share/zsh/site-functions`. A copy there that no package owns made pacman refuse to install the OSTT packages ("exists in filesystem"). If you installed zsh completions this way before, remove the old file with `sudo rm /usr/share/zsh/site-functions/_ostt` before installing an OSTT package.

## 0.0.36 - 2026-11-30

### Added

- Cloud model: ElevenLabs `scribe_v3`, the successor to Scribe v2. It takes every Scribe v2 param, plus `numbers_format` (`digits` or `words`) and `secondary_language_codes` for audio with more than one language, which needs `language_code` set. Scribe v2 stays available, now labelled as the previous generation, and no default changes.
- `ostt paste` reads text from stdin and pastes it into the focused app using `[output.paste]`. Integrations such as the Omarchy dictation plugin use it to paste only after checking which window has focus.
- `ostt model current --format json` prints `model`, `provider`, `model_id` and `local`. `ostt model current` exits non-zero when no model is selected.

### Changed

- The built-in AI agents run with as little extra as each CLI allows: hooks, plugins, skills, project context files, browsers and telemetry are turned off, so a processing action only processes your text. GitHub Copilot reads the prompt from stdin, so other local users can no longer read it while it runs, and it now works in integrations such as the Omarchy dictation plugin. `ostt agent models gemini-cli` lists the models Gemini CLI offers.
- The built-in agents need recent CLI versions: older ones may reject the new flags, and every processing action with that agent then fails. Tested versions: Claude Code 2.1.328, GitHub Copilot 1.0.114, Codex 0.170.0, OpenCode 2.3.2, Gemini CLI 0.69.0, Pi 1.5.2, Oh My Pi 19.0.0 and Hermes 0.21.3. If processing fails with an unknown option, update the agent's CLI.
- Building from source needs Rust 1.89 or newer.
- Lists in the history, process, keyword and replacement screens start at the left edge, and history dates are dimmer so the transcription stands out.

### Fixed

- ostt sends `ydotool` the paste keys as raw key codes instead of names such as `ctrl+v` (#88).
- Restoring your clipboard after auto-paste no longer corrupts an image or other non-text content you had copied, and keeps trailing newlines.
- On Hyprland, auto-paste no longer gives up when the target window is briefly unfocused.
- Every popup terminal opens with the window title `ostt`, so one window rule matches them all.
- Pressing the recording hotkey again while ostt is encoding or transcribing no longer kills ostt.
- Flags given before `record`, such as `ostt -c record`, are no longer ignored.
- The recording screen no longer uses more CPU the longer you record.
- Recording works with microphones that capture 32-bit float, 32-bit integer or unsigned 16-bit audio.
- Custom encoders such as `libmp3lame`, `opus` and `pcm_s16le` save recordings with the right file extension.
- ostt keeps your 10 most recent recordings by when they were saved, and `ostt retry` and `ostt replay` count from the newest one, also across daylight-saving and time-zone changes.
- Transcription history stays in order when daylight-saving time ends, one damaged entry no longer hides the whole history, and several ostt instances can save to it at once without "database is locked" errors.
- Local models are checked against their SHA-256 checksum before they are used, and a download that does not match is deleted. Models from the remote registry must come over HTTPS with a checksum.
- The local model daemon:
  - only loads models in one copy at a time
  - stops cleanly on `SIGTERM` and Ctrl-C
  - handles several requests at once
  - refuses requests meant for a different model than the one it has loaded
  - waits for the old daemon to exit when it reloads
  - writes service files that work when the path to ostt contains spaces
- `ostt transcribe clip.wav` with a relative path works when the daemon runs as a service in another folder.
- When the daemon fails to transcribe, ostt reports the error instead of loading the model a second time itself, which could run out of GPU memory.
- Cloud providers never pass your API key on to another server when they redirect a request.
- `timeout_secs` works for every cloud provider and can also be set per model. Connecting to a provider gives up after 10 seconds.
- Audio is uploaded with a content type that matches the file instead of always as one format.
- ElevenLabs multichannel transcripts are read correctly (#103).
- Berget realtime transcription stops at its deadline.
- AssemblyAI no longer retries uploads the server rejected.
- External `command` providers get `{audio_path}` as exactly the audio path wherever it appears: bare, in double quotes, or in single quotes such as `curl -F 'file=@{audio_path}'`. The command, and everything it starts, stops on a timeout, on cancellation, and when ostt is closed or interrupted.
- Bash processing actions no longer hang on long transcripts. The command, and everything it starts, also stops on a timeout, on cancellation, and when ostt is closed or interrupted.
- A transcript that contains `</text>` no longer breaks the prompt sent to a processing agent.
- If `~/.local/share/ostt/credentials` is not valid TOML, ostt reports an error instead of acting as if no key were saved, and saving a key no longer replaces all your stored keys.
- ostt writes `ostt.toml` in one step, so a crash cannot leave it half-written, and keeps it a link when it is linked from a dotfiles folder.
- `ostt completions install` creates completion files with normal permissions again, not readable only by you.
- API keys and the query strings of model download URLs, which can hold signed tokens, are kept out of logs.
- Updated dependencies with published security advisories, including OpenSSL, rustls and the bundled SQLite.

## 0.0.35 - 2026-11-08

### Fixed

- Local Parakeet models accept a `language` param in the config and with `--param`. Klang Pianissimo's Danish and Swedish GGUF models require `language=da` and `language=sv`; previously OSTT dropped these settings from the config and rejected them on the command line.
- macOS checks and release builds use supported macOS 15 runners instead of the retired macOS 14 runner configuration.

## 0.0.34 - 2026-10-30

### Fixed

- Everything ostt keeps is readable only by you, from the moment it starts. Every command sets a private umask, so whatever it creates is mode 0600, and makes the data, config and log directories private before it reads or writes anything. Before, a custom model URL, which can be a signed download link, was saved in `models.json` readable by other local users when the model picker ran before anything else had made the data directory private.
- Files an earlier version left readable, such as `models.json`, recordings, logs and `ostt.toml`, are restricted when ostt next starts, including an `ostt.toml` linked from a dotfiles folder.

## 0.0.33 - 2026-10-29

### Added

- `ostt process list --format json` says for each action whether its agent takes the prompt as a command-line argument (`prompt_in_args`), with `process.default_tool` applied, so a program can avoid such actions without reading `ostt.toml`.

### Fixed

- Transcription history, recordings, logs, credentials and the config are kept where only you can read them. ostt's data, config and log directories are created readable only by you, and existing ones are restricted when ostt next uses them. The history database is created with mode 0600, and an existing one, with its journal, is restricted before it is opened. Under the usual umask they were readable by other local users. If others have accounts on your computer, consider replacing the API keys saved with `ostt auth`.
- A recording is converted from a temporary file in the recordings directory, readable only by you, instead of one in the shared temporary folder that other local users could read or replace.
- Saving an API key writes a new credentials file and renames it into place, so a copy of the old file opened earlier does not show the new key.
- When an agent fails without an error message, the error no longer includes its output, which can be your processed words; the log still has it.
- Without `XDG_RUNTIME_DIR`, ostt refuses a runtime directory in the temporary folder that is not yours, or a link to one another user made, instead of writing into it or trusting the recording PID file in it. The daemon's socket is in the private data directory, so only you can connect to it.

## 0.0.32 - 2026-10-26

### Added

- `ostt agent list` shows which agents take the prompt as a command-line argument, which other local users can read while the agent runs (GitHub Copilot), and its JSON has `prompt_in_args`.
- `ostt agent models grok` and `ostt agent models cursor` list the models Grok and Cursor offer, so the Omarchy setup lets you pick one instead of typing it. An agent's `models_pattern` picks the models out of what its `models_command` prints.

### Changed

- Grok and Cursor read the prompt from stdin instead of a command-line argument, so other local users cannot read it and it is no longer limited to 128 KB.

### Fixed

- The credentials file is created readable only by you. Saving a key could leave a new file readable by other local users for a moment, until its permissions were set.

## 0.0.31 - 2026-10-26

### Added

- `--attach <image>` sends an image to the processing action along with the text, e.g. `ostt transcribe rec.wav --process clean --attach screen.png`. It works wherever `--process` does, and with `ostt process` to rerun an action. Agents that take images receive it (Claude Code, Codex, OpenCode, Gemini CLI, Pi, Oh My Pi and GitHub Copilot); bash actions get its path in `$OSTT_ATTACHMENT`.
- Agents for AI actions are now data instead of code. ostt ships built-in agents for Claude Code, Codex, OpenCode, Gemini CLI, Pi, Oh My Pi, Hermes, GitHub Copilot, Grok, Cursor and OpenClaw, and `[process.agents.<id>]` in `ostt.toml` adds an agent or replaces a built-in one: its command with `{model}`, `{workdir}` and `{prompt}` placeholders, how it takes an image, and the environment variables and files it needs. An action's `tool` names any agent id; the existing ids keep working. `ostt agent list [--format json]` lists agents, whether each is installed (and where), and whether it takes images; `ostt agent models <id>` lists the models an agent offers. `ostt process list --format json` says for each action whether it takes an image (`images`) and why its agent can't run (`error`), and prints `[]` when there are no actions. AI actions take an optional `timeout_secs` (default 300).
- Processing actions take an optional `description`, a one-line explanation shown under the action's name in the action picker and included in `ostt process list --format json`.

### Changed

- Every built-in agent runs with its tools switched off, in a new empty working directory, so text in a transcript or screenshot cannot make it run commands or read and change files (#119). Claude Code could still use tools that need no approval, such as reading files; Codex, OpenCode and Gemini CLI could use their tools.
- Agents now run in a new empty working directory instead of ostt's, so `tool_args` with relative paths or that rely on project files (AGENTS.md, CLAUDE.md, `.codex`) behave differently. Codex runs with `--ignore-user-config`, so its `model_provider` and profiles in `~/.codex/config.toml` no longer apply, and OpenCode actions need OpenCode 2.0 or later. To keep the old behaviour, replace the agent in `[process.agents]`.
- Claude Code actions now read Claude's structured output, so a failure shows Claude's reason instead of raw output.
- An empty transcription is no longer sent to the processing action.
- A `--process` action that does not exist is reported before recording or transcribing, not after.
- OpenCode actions no longer run `opencode --version` first, which added up to a second to each action.
- `--paste` returns as soon as the text is pasted. The previous clipboard is still restored after `restore_delay_ms`, by a background ostt process, so a dictation popup closes about 750 ms sooner.
- When a processing action fails, `record`, `transcribe` and `retry` output the unprocessed transcription instead (stdout, file, clipboard or paste), so the words are not lost, and exit with status 3 to show that processing failed.

### Fixed

- Agents that time out are now stopped, together with any processes they started, instead of left running. When a signal ends ostt while an agent runs (Ctrl+C, or `kill`), ostt stops the agent and removes its working directory first.
- A large prompt can no longer block a processing action before its timeout starts, and a tool that exits early reports its own error instead of "Broken pipe".

## 0.0.30 - 2026-10-21

### Added

- Local Whisper models use saved `ostt keyword` terms as a glossary, so names and terms come out spelled right. A new `prompt` param adds context, e.g. `--param prompt="A Rust code review."`. A daemon started by an earlier version ignores both until `ostt daemon restart`.
- Press `s` on the `ostt model` screen to start or stop the local model daemon. The footer shows its state, loaded model and backend, for example `daemon on · parakeet-ultra · CUDA0`.
- `ostt daemon status` shows the backend and device the daemon's model runs on, and daemon transcription logs name the backend, so GPU use can be checked without searching old logs.

### Changed

- OSTT no longer rewrites `ostt.toml` on upgrade. The `config_version` line it used to update never drove a migration; new configs omit it and existing ones keep loading with it.
- Keywords are stored in `ostt.toml` under `[transcription].keywords` instead of `keywords.txt`, so they can be edited with the rest of the config. On first run OSTT moves existing keywords over and renames the old file to `keywords.txt.migrated`; keywords already in `ostt.toml` take precedence.
- The model screen no longer marks the daemon's model with a `run` badge; the footer shows it instead. Activating a local model while the daemon runs reloads it in the background, without freezing the screen.
- A process action with an unknown or missing `type` is skipped with a warning instead of stopping the config from loading. Broken `bash` and `ai` actions are still reported as errors.

### Fixed

- Selecting a model and saving replace rules no longer rewrite whole sections of `ostt.toml`. Only the changed values are written; comments, formatting and other keys are kept.
- `ostt model select` for an installed local model no longer fails with "not found" when the model registry was never cached, for example after copying a model file in by hand. It fetches the registry once and retries.

## 0.0.29 - 2026-10-20

### Added

- Cloud models: OpenAI `gpt-transcribe`, AssemblyAI `universal-3-5-pro` and `universal-2`, Deepgram `nova-3-medical` and `nova-3-pharma`, ElevenLabs `scribe_v2_medical`, and DeepInfra Qwen3 ASR 0.6B/1.7B and Nemotron 3.5 ASR Multilingual.
- OpenAI GPT Transcribe supports native `keywords` and `languages` lists. Saved OSTT keywords use the native keyword field; an explicit list overrides them.
- Local Parakeet models: `parakeet/parakeet-ultra` (25 European languages), `parakeet/parakeet-tdt-0.6b-v3` (25 European languages), `parakeet/parakeet-tdt-0.6b-v2` (English) and `parakeet/parakeet-tdt_ctc-110m` (English). They run offline with the same GPU support and daemon as Whisper, detect the language themselves and take no params.
- Custom Parakeet `.gguf` models can be added from the model picker. OSTT detects whether a custom model is Whisper or Parakeet from the file.
- The last downloaded model registry is cached, so downloaded models keep working offline.

### Changed

- Refreshed cloud model descriptions and parameter schemas against provider documentation. AssemblyAI Universal 3.5 Pro includes Universal 2 as a language fallback; an explicit `language_code` disables automatic language detection unless overridden.
- The downloadable model catalog adds English Whisper, Distil-Whisper v3.5 and selected quantized models. All curated downloads are revision-pinned and have SHA-256 checksums; the legacy Whisper-only list remains synchronized.
- Local transcription now runs on [transcribe.cpp](https://github.com/handy-computer/transcribe.cpp) instead of whisper-rs. Existing Whisper models keep working without a new download, and CPU transcription is considerably faster.
- The model registry moved to `models-v2.json`. Older OSTT versions keep reading `models.json`, which stays Whisper-only.
- Downloads with a published checksum are verified, and the model picker shows "Verifying" while the check runs.
- The logs list the available inference devices and report which backend each model actually runs on.
- Cargo features `whisper-cuda` and `whisper-vulkan` are now `cuda` and `vulkan`; the old names still work. Vulkan builds need SPIRV-Headers.
- Unknown config contents no longer stop OSTT from starting. Sections for unknown providers or models no longer offered, unknown settings and params, and deprecated sections are ignored and noted in the log. Broken TOML and invalid values for known settings are still errors.

### Removed

- Retired cloud choices: AssemblyAI `universal-3-pro` (select `universal-3-5-pro`) and DeepInfra's unavailable Whisper Large/Medium/Small/Base/Timestamped Medium entries (select Large v3, Turbo or Qwen3 ASR). Config sections for these IDs are ignored; a selected one must be replaced with `ostt model`.
- Unsupported `prompt` on OpenAI's diarization model and legacy `keywords` boosting on Deepgram Nova 3. Use Nova 3 `keyterm` instead.
- The Whisper params `no_timestamps` and `entropy_thold`, which had no effect with the new engine. Configs that still set them keep loading; the params are ignored and noted in the log.

### Fixed

- OpenAI diarization no longer receives saved keywords as an unsupported prompt, and defaults to automatic chunking so recordings over 30 seconds work.

## 0.0.28 - 2026-10-12

### Changed

- The `model`, `history`, `keyword` and `replace` screens and the process-action picker now use ratcn: movable dialogs with clickable buttons, mouse and paste support in lists and inputs, and colors that follow the terminal theme. Recording popups are unchanged.
- Ctrl+C during a model download now cancels the download before quitting, so no partial model file is left behind.
- The process-action picker is now shown even when only one action is configured.

### Fixed

- Fixed a select timeout on macOS by updating rustix to 1.1.5.

## 0.0.27 - 2026-09-24

### Added

- Swedish transcription with Klang AI Pianissimo through Berget (`berget/klang/pianissimo`). OSTT sends the completed recording through Berget's realtime WebSocket API and returns the final transcript; text is not displayed during recording. Supports `language` (default `sv`) and positive `chunk_seconds` (default `3`). Keyword boosting, prompts, and temperature are not supported.

### Fixed

- Berget Whisper requests now send timestamp granularities as CSV and label audio uploads with the correct MIME type. Requests have a 10-second connection timeout and a 30-minute total deadline covering upload, processing, and response reading, with regression coverage for request serialization, response parsing, and timeouts.

## 0.0.26 - 2026-09-20

### Added

- CUDA 13 builds. Releases now ship a `cuda13` archive, `.deb`, and `.rpm` alongside the CUDA 12 `cuda` ones. CUDA 12 and CUDA 13 runtimes are not interchangeable, so there is one build for each; CUDA 13 does not support Maxwell, Pascal, or Volta GPUs, which keep working with the CUDA 12 build.
- The install script accepts `--gpu MODE` (`auto`, `cpu`, `cuda`, `cuda13`, `vulkan`) to choose a build explicitly instead of relying on detection.

### Fixed

- The install script could fail to notice an installed CUDA toolkit and silently install the CPU build, notably on Arch and CachyOS. Detection is now reliable, picks the CUDA build that matches the installed CUDA version and the GPU, and falls back to the Vulkan build (real GPU acceleration) rather than CPU when no matching CUDA runtime is present. Reported by @jdufner in [#91](https://github.com/kristoferlund/ostt/issues/91).
- CUDA builds were slower than they should have been: they contained optimized kernels for a single GPU architecture, so most NVIDIA cards ran generic code. CUDA builds now include kernels for every supported architecture. Archives are larger as a result.
- CUDA builds could crash at model load on CPUs without AVX-512, because they inherited the CPU features of the build machine. All GPU builds now target a fixed AVX2 baseline.
- The CUDA `.deb` packages declared almost no dependencies, and the `ostt`, `ostt-cuda`, `ostt-cuda13`, and `ostt-vulkan` packages could not be swapped for one another without manual cleanup. Both fixed for `.deb` and `.rpm`.
- `ostt --version` now reports `-cuda13` for the CUDA 13 build instead of `-cuda`.
- Recording no longer hangs silently when the capture device opens but delivers no audio. ostt now fails after 5 seconds with an error naming the device and pointing at the audio stack, logs `First samples received from audio device` on the first buffer so its absence localises the fault, and surfaces audio stream errors that previously only reached the log. Silence is unaffected: a silent room still delivers buffers, only a dead capture stream delivers none. Reported by @ocewers in [#92](https://github.com/kristoferlund/ostt/issues/92).

## 0.0.25 - 2026-06-10

### Changed

- Audio capture now uses the system `default` input device by default instead of requiring a named device.
- The volume meter now calibrates itself by default (`reference_level_db = "auto"`). The meter scale adapts to the observed speech level — fast attack, slow release — so metering works out of the box regardless of OS input gain, on macOS and Linux alike. Setting a numeric `reference_level_db` keeps the previous fixed-reference behavior.
- The red peak indicator now means actual clipping (signal within 3 dB of full scale) when using auto mode, instead of crossing an arbitrary configurable level. When the signal clips, the entire recording footer lights up red for 1.5 seconds. `peak_volume_threshold` now only applies with a fixed reference level.
- Simplified the recording footer: removed the red recording dot and the rapidly flickering instantaneous volume value, leaving the duration and the peak-hold percentage.
- Polished the spectrum visualization: bars now rise instantly and fall with gravity, per-column peak caps sink slowly after loud moments, the spectrum is mirrored center-out so voice fundamentals sit in the middle of the screen, and the whole display dims while recording is paused.

### Fixed

- Clipping detection now checks the raw multi-channel input before mono downmixing, so single-channel microphones on multi-channel interfaces no longer hide true peaks.

## 0.0.24 - 2026-06-09

### Fixed

- `ostt -c` no longer hangs indefinitely on X11 when using xclip. The `-quiet` flag prevented xclip from forking to the background, causing ostt to wait forever. Stdout/stderr were already suppressed via Rust's `Stdio::null()`, making `-quiet` redundant. Reported by @plittlefield in [#85](https://github.com/kristoferlund/ostt/issues/85).

## 0.0.23 - 2026-06-09

### Fixed

- `ostt daemon start` failed with "No local model is active" even after selecting a model via `ostt model`. The daemon's startup check was matching against the old provider identifier `"local"` instead of `"whisper"`, so it could never find the active model.

## 0.0.22 - 2026-06-09

### Added

- GPU builds now report the active backend and detected GPU device (with VRAM) in the log at startup, both before and after model load. The daemon path now also captures whisper.cpp's own backend selection messages via logging hooks.
- `ydotool` is now tried automatically as a Wayland paste fallback between `wtype` and `xdotool`, enabling `--paste` on GNOME Wayland and other compositors where `wtype` is unsupported. No configuration required.

### Changed

- `ostt --version` now appends `-vulkan` or `-cuda` for GPU builds so users can identify which variant they have installed.
- Release asset filenames now include the version number (e.g. `ostt-0.0.22-x86_64-unknown-linux-gnu-vulkan.tar.gz`).
- Audio device errors now fire a desktop notification in addition to showing in the TUI, so the error is visible even when running in popup mode. The error message for output-only default devices now points users to `ostt config list-devices`.

### Fixed

- xclip no longer prints "Waiting for selection requests" noise to the terminal on X11.
- The `--paste` failure message on GNOME Wayland now tells users to install `ydotool` and start `ydotoold` rather than leaving them without options.

## 0.0.21 - 2026-06-08

### Changed

- List-based TUI screens now use consistent scroll-margin behavior across model, keyword, replace, history, and process action views.
- Popup error notifications now use a shared notifier with desktop notifications first, terminal OSC fallback for supported terminals, and stderr as the final fallback.
- `ostt model` now opens on the currently active model instead of the first row.

### Fixed

- Improved `--paste` failure messages on GNOME Wayland so users are told when auto-paste is unavailable for native Wayland apps and the transcribed text remains in the clipboard.
- Fixed `ostt model select whisper/<model>` for installed standard local Whisper model files that are not persisted in local model metadata.
- Fixed test environment isolation so running the test suite cannot write to the user's real `~/.config/ostt/ostt.toml` when `XDG_CONFIG_HOME` is set.

## 0.0.20 - 2026-06-05

### Changed

- Popup recording now opens before audio setup completes, so first-run setup, microphone, model, API key, and ffmpeg errors appear inside the popup instead of failing silently.
- Popup error screens now show clearer causes and next steps, including platform-specific ffmpeg guidance.
- Paste and clipboard failures are now surfaced to users instead of being hidden in the launching process.
- `ostt launch --paste` now waits for focus to return before pasting on supported desktops, including macOS and Hyprland.

## 0.0.19 - 2026-06-03

### Added

- Added `--paste` output mode for record, transcribe, retry, process, and launch flows, using configurable `[output.paste]` clipboard-backed paste settings.
- Added deterministic text replace rules configured under `[text.replace]`, applied before processing/output/history, with an `ostt replace` TUI for managing rules.
- Added external `command/<profile>` transcription providers that run configured shell commands with `{audio_path}` and read transcript text from stdout.
- Added external `http/<profile>` transcription providers for OpenAI-compatible `/v1/audio/transcriptions` endpoints with validated request params.

### Changed

- `ostt model` now uses a unified picker with custom, cloud, and local models in one list.
- `ostt model list` and `ostt model select` now support configured `command/*` and `http/*` profiles.

## 0.0.18 - 2026-06-02

### Changed

- Replaced public transcription model option terminology with params: use repeatable `--param key=value` and `ostt model params [PROVIDER/MODEL] --format table|json`.
- Moved persistent transcription params to top-level provider tables: `[provider.params]` for provider defaults and `[provider."model".params]` for model overrides.
- Renamed the built-in local Whisper provider ID from `local` to `whisper`, so local model IDs use `whisper/<model>`.
- Local model registry entries now carry `provider_id`, and `ostt model local download/remove` accepts either `MODEL_ID` or `PROVIDER/MODEL`.
- Local Whisper audio format is now resolved from `[whisper].output_format`, `[whisper."model"].output_format`, or the built-in Whisper default instead of mutating global `[audio].output_format`.

### Removed

- Removed support for deprecated `[providers]`, `[model_options]`, `[audio].sample_rate`, `[[process.actions]]`, and `provider = "local"` config shapes. OSTT now fails loudly with targeted configuration errors for these old formats.

## 0.0.17 - 2026-06-02

### Added

- Added per-run model option overrides with repeatable `--mo key=value`, validated against the selected provider/model option schema for supported transcription providers.
- Added `ostt model options [PROVIDER/MODEL] --format table|json` to list supported model option keys for scripting.
- Added per-model local Whisper options under `[model_options."local/<model>"]`, using the same keys as `[providers.local]`.
- Added OpenAI `gpt-4o-transcribe-diarize` and validated JSON-safe OpenAI transcription options for logprobs, Whisper timestamp metadata, and diarization requests.
- Added validated JSON-safe Groq transcription options for `response_format` and `timestamp_granularities` based on Groq's speech-to-text documentation.
- Added more DeepInfra speech-recognition models and validated DeepInfra-native options including `initial_prompt`, `task`, `chunk_level`, and `chunk_length_s`.
- Added validated Berget transcription options for JSON-safe response format, word alignment, diarization, speaker embeddings, chunk size, and batch size.
- Added validated ElevenLabs Scribe options for timestamps, file format, entity detection/redaction, diarization rules, and speaker-role detection rules.
- Added validated Mistral Voxtral transcription options for `language`, `temperature`, `timestamp_granularities`, `diarize`, and `context_bias`.

### Changed

- Transcription request options are now model-scoped under `[model_options."provider/model"]` instead of provider-scoped settings under `[providers.*]`.
- `openai/gpt-4o-transcribe` now honors `--mo prompt=...` and saved `ostt keyword` terms as prompt context.

### Removed

- Removed the misleading `audio.sample_rate` configuration setting. Recording now uses the input device sample rate, while local transcription compatibility is controlled by `audio.output_format = "pcm_s16le -ar 16000"`.

## 0.0.16 - 2026-06-01

### Added

- Added per-run transcription model selection with `-m, --model <PROVIDER/MODEL>` for `ostt`, `ostt record`, `ostt transcribe`, `ostt retry`, and `ostt launch`. The override applies only to the current invocation and does not change the saved default model.
- Added scriptable CLI actions for models, keywords, auth, history, config helpers, logs, and local model download/removal.

### Changed

- Cloud transcription models now use provider/model identities such as `deepgram/nova-3`, `deepinfra/openai/whisper-large-v3`, and `berget/KBLab/kb-whisper-large`, replacing older OSTT-invented model IDs.
- Local model UI and error messages now show full public IDs such as `local/turbo`.
- Cleaned up command syntax: `ostt keyword` replaces `ostt keywords`, `ostt config list-devices` replaces `ostt list-devices`, `ostt process list` replaces `ostt process --list`, and `ostt completions install <shell>` replaces `ostt completions <shell> --install`.
- Record-only options no longer appear in unrelated management command help.

## 0.0.15 - 2026-05-27

### Fixed

- Fixed Kitty popup launch behavior by using cell-based dimensions, supported window flags, macOS app bundle detection, configured positioning, and automatic quit when the popup closes.

## 0.0.14 - 2026-05-22

### Fixed

- Fixed macOS local artifact builds by removing a Linux-only runtime directory fallback from shared code.

## 0.0.13 - 2026-05-22

### Changed

- `ostt model` now shows the currently selected provider/model before choosing between local and cloud models.
- Routine popup/recording lifecycle messages now log at debug level to keep normal logs quieter.

### Fixed

- `ostt launch` now targets only the active recorder process via a recorder-owned runtime PID file, preventing the hotkey from accidentally signaling the local model daemon.
- Model selection now uses only `[transcription]` in `ostt.toml`; the legacy `~/.local/share/ostt/model` file is ignored and no longer migrated.
- Avoided printing duplicate logos during authentication flows.
- Improved error screen text color for better readability.

## 0.0.12 - 2026-05-21

### Added

- **Local transcription** — Run transcription fully offline using whisper.cpp. Metal is enabled on all macOS builds (Apple Silicon ~180 ms). CUDA and Vulkan builds are available for Linux. The install script auto-selects the right GPU variant.
- **Local model management** — `ostt model` lets users browse, download, activate, and delete local models from a hosted registry. Custom models can be added via Hugging Face URLs or direct `.gguf`/`ggml-*.bin` links.
- **Local model daemon** — A persistent background process keeps the model loaded between transcriptions, eliminating per-call startup cost. Managed via `ostt daemon start|stop|restart|status|install|uninstall`. Installs as a launchd service (macOS) or systemd user unit (Linux). Daemon logs are merged into `ostt logs`.
- **Mistral provider** - New transcription provider with Voxtral Mini Transcribe and Voxtral Mini 2602 models. Supports optional language hints via `[providers.mistral].language`.

### Changed

- Updated model picker UI, dialogs, and toasts to use terminal ANSI colors and consistent local/cloud model screens.

## 0.0.11 - 2026-05-13

### Fixed

- Preserved user `ostt.toml` changes during version updates and added validation for the embedded default config template.

### Added

- Added process-level default AI tool and model settings for processing actions.
- **Shell completions** - `ostt completions <shell> --install` auto-detects the shell and writes completions to the standard system directory. Native packages (`.deb`, `.rpm`) ship completion files pre-installed. The AUR PKGBUILD generates them at build time.

## 0.0.10 - 2026-05-12

### Fixed

- Fixed invalid TOML in the embedded default config template for AssemblyAI language detection options.
- Suppressed VLC GUI and DBus noise during `ostt replay` on Linux by using terminal-friendly playback commands.
- Added ARM64 Linux package builds so Ubuntu arm64 users can install a matching `.deb` package.

## 0.0.9 - 2026-05-12

### Added

- **Process command** - New `ostt process` subcommand for running processing actions on history items. New `-p`/`--process` flag on `record`, `transcribe`, and `retry` commands for post-transcription processing. Includes AI tool execution (OpenCode, Claude Code, Gemini CLI, Codex CLI), bash command execution, and an action picker TUI for selecting which action to run. Actions are configured under `[process.actions]` in `~/.config/ostt/ostt.toml`.
- **Launch command** - New `ostt launch` subcommand for cross-platform popup recording. Opens a terminal popup that starts recording immediately, with toggle support (press hotkey again to stop). Auto-detects ghostty, kitty, alacritty, foot, konsole, gnome-terminal, and xfce4-terminal. Replaces the old Hyprland-specific float script.
- **ElevenLabs provider** - New transcription provider with Scribe v2 and Scribe v1 models. Supports optional language hints via `[providers.elevenlabs].language_code`.
- `.deb` package for Debian/Ubuntu/Mint installation via `cargo-deb`
- `.rpm` package for Fedora/RHEL/openSUSE installation via `cargo-generate-rpm`
- Both packages are automatically built and uploaded to GitHub Releases via CI
- **GNOME setup guide** - Platform-specific README in `environments/gnome/`
- **KDE Plasma setup guide** - Platform-specific README in `environments/kde/`

### Removed

- **Hyprland float script** - Removed legacy `ostt-float.sh` and `alacritty-float.toml` generation. Superseded by the new `ostt launch` command.
- **macOS Hammerspoon config** - Removed `init.lua` generation. Superseded by the new `ostt launch` command.

## 0.0.8 - 2026-03-31

### Added

- **Transcribe command** - Transcribe pre-recorded audio files without recording (`ostt transcribe <file>`). Enables use of OSTT's transcription pipeline in non-interactive workflows such as CI pipelines, GitHub Actions, or agentic scripts. Supports the same output flags as `record` and `retry` (`-c` for clipboard, `-o` for file, stdout by default). Alias: `t`.
- **Deepgram language detection** - Enable automatic language detection with `detect_language` option (default: true). Previously Deepgram defaulted to English only.
- **Deepgram language detection restriction** - Restrict detectable languages with `detect_language_codes` option. For example, `detect_language_codes = ["en", "es"]` will only detect English or Spanish.
- **AssemblyAI provider** - New transcription provider with the `universal-3-pro` model. Configurable via `[providers.assemblyai]` in `ostt.toml`.
- **Berget provider** - New transcription provider with 3 models: KB Whisper Large (Swedish optimized), NB Whisper Large (Norwegian optimized), and Whisper Large V3 (general-purpose). All data stays within Sweden.

### Fixed

- **Transcription cancel support** - Users can now press Escape, q, or Ctrl+C to cancel during transcription. Previously the UI was stuck until the API responded.
- **ErrorScreen reserved for TUI commands** - Non-TUI commands (retry, transcribe) now use standard error output instead of launching a full-screen error display.
- **macOS Hammerspoon popup** - Fixed terminal noise in Ghostty popup by launching `ostt` via `clear; exec` through a login shell.

## 0.0.7 - 2026-02-05

### Added

- **Output mode configuration** - Control transcription output destination with CLI flags:
  - Default: outputs to stdout for piping to other commands
  - `-c` flag: copy to clipboard
  - `-o <file>` flag: write to file
- **Top-level record options** - `-c` and `-o` flags now available at CLI top level without explicit `record` command (e.g., `ostt -c` equivalent to `ostt record -c`)
- **Automatic log rotation** - Log files kept for 7 most recent days; older logs automatically deleted on startup
- **Version tracking and auto-updates** - Application version tracked in config; app-managed files (float script, Alacritty config) automatically updated on version changes
- **Retry command** - Re-transcribe previous recordings without re-recording audio (`ostt retry` or `ostt retry N`)
- **Replay command** - Playback previous recordings using system audio player (`ostt replay` or `ostt replay N`)
- **Recording history** - Maintains history of 10 most recent audio recordings with automatic rotation
- **Command aliases** - Short aliases for common commands: `r` (record), `a` (auth), `h` (history), `k` (keywords), `c` (config), `rp` (replay)
- **Rich help system** - Two-tier help with `-h` (short) and `--help` (long with examples)
- **Improved error messages** - Typo suggestions and better command-not-found errors
- **Shell completions** - Generate completion scripts for bash, zsh, fish, and PowerShell (`ostt completions <shell>`)

### Changed

- **CLI framework migration** - Migrated from manual argument parsing to clap for better UX and maintainability
- `ostt record` now outputs to stdout by default (enables shell piping) instead of clipboard
- **Audio player priority on Linux** - Replay command now prefers mpv for better user experience (falls back to vlc, ffplay, paplay, xdg-open)
- **Hyprland window rules syntax** - Updated to new Hyprland window rule syntax with dynamic expressions and `match:` patterns (BREAKING CHANGE)
- **Float script defaults to clipboard** - `ostt-float.sh` now defaults to `-c` (clipboard) if no arguments provided; existing Hyprland configs continue to work
- **BREAKING CHANGE for Hyprland/macOS popup users**: Default output changed to stdout. Update your integration scripts to add `-c` flag for clipboard output. See upgrade guides:
  - [Hyprland Upgrade Guide](environments/hyprland/README.md#upgrading-from-005)
  - [macOS Upgrade Guide](environments/macOS/README.md#upgrading-from-005)

### Fixed

- Transcribed text no longer includes leading/trailing whitespace added by transcription models
- Log rotation now properly removes old log files (previously accumulated indefinitely)

## [0.0.5] - 2025-12-27

### Added

- **Frequency spectrum visualization** - Real-time FFT-based audio spectrum display (new default visualization)

### Changed

- Error message centering now accounts for multi-line text, centering entire message block vertically

### Fixed

- Segmentation fault on macOS when listing audio devices with incompatible hardware
- Vertical centering of multi-line error messages

## [0.0.4] - 2025-12-05

### Added

- **DeepInfra provider** with 2 models: Whisper Large V3 and Whisper Base
- **Groq provider** with 2 models: Whisper Large V3 and Whisper Large V3 Turbo
- Logging configuration documentation in README with `RUST_LOG` environment variable support

### Changed

- Default log level changed from `debug` to `info` for cleaner log output
- Improved logging clarity: reduced redundant messages and moved verbose logs to DEBUG level
- Keywords UI input text now uses clean white color instead of yellow
- Help text on keywords and history screens now shows "esc/q exit" instead of "q quit"
- Suppressed redundant error message when canceling auth command

## [0.0.3] - 2025-12-02

### Fixed

- Fixed `ostt-float.sh` script to correctly locate ostt binary when installed via package managers (Homebrew, AUR, shell installer)
- Fixed Hyprland hotkey binding syntax in documentation - added missing description parameter for `bind` command

### Migration Notes

**Linux users upgrading from v0.0.2:**
- Update `~/.local/bin/ostt-float` script: Manually update using the [latest version](https://github.com/kristoferlund/ostt/blob/main/environments/hyprland/ostt-float.sh)
- Update Hyprland hotkey binding in `~/.config/hypr/hyprland.conf`:
  ```diff
  - bind = SUPER, R, exec, bash ~/.local/bin/ostt-float
  + bind = SUPER, R, ostt, exec, bash ~/.local/bin/ostt-float
  ```
- Reload Hyprland config: `hyprctl reload`

## [0.0.2] - 2025-11-28

### Added

- Initial public release
- Real-time audio recording with waveform visualization
- Speech-to-text transcription via OpenAI and Deepgram providers
- Transcription history browser with clipboard integration
- Keyword management for improved transcription accuracy
- Hyprland/Omarchy floating window integration
- Cross-platform support (Linux and macOS)
- Multiple installation methods (Homebrew, AUR, shell installer)
