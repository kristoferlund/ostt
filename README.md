<p align="center">
  <img src="./ostt.png" width="160" alt="OSTT logo" />
</p>

<p align="center">
  <strong>Local, open source speech-to-text for the terminal on Linux and macOS</strong>
</p>

<p align="center">
  <a href="https://github.com/kristoferlund/ostt/stargazers"><img src="https://img.shields.io/github/stars/kristoferlund/ostt?style=flat&color=yellow" alt="Stars"></a>
  <a href="https://github.com/kristoferlund/ostt/commits/main"><img src="https://img.shields.io/github/last-commit/kristoferlund/ostt?style=flat" alt="Last Commit"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/kristoferlund/ostt?style=flat" alt="License"></a>
</p>

<p align="center">
  <a href="#install">Install</a> •
  <a href="#quick-start">Quick Start</a> •
  <a href="#local-models">Local Models</a> •
  <a href="#streaming">Streaming</a> •
  <a href="#commands">Commands</a> •
  <a href="https://ostt.ai">Docs</a>
</p>

---

OSTT turns speech into text on your own machine. Press a hotkey, speak, and the text lands where you need it: the app you were typing in, the clipboard, a file, stdout, or an AI prompt or shell command first.

Transcription runs locally by default. OSTT downloads and runs Parakeet, Whisper, Moonshine and Voxtral models through its built-in engine, with GPU acceleration through Metal on macOS and CUDA or Vulkan on Linux. No account, API key or network connection is needed once a model is downloaded. A background daemon keeps the model loaded, so dictation starts at once, and streaming models transcribe while you are still speaking.

Cloud models are there when you want them. Bring your own key for OpenAI, Deepgram, Groq, DeepInfra, AssemblyAI, Berget, ElevenLabs or Mistral, and retry any saved recording with another model, local or cloud.

> [!TIP]
> Bind `Alt+Space` to `ostt launch --paste` for a global dictation hotkey. Press once to start recording, again to stop, and the text is pasted into the app you were using.

<video src="https://github.com/user-attachments/assets/8df8afb8-04f6-44d7-8cf3-8e40c4816d40" controls width="600">
  Your browser does not support the video tag.
</video>

## Install

```bash
curl -fsSL https://ostt.ai/install | bash
```

The installer picks the right build for your machine (CPU, CUDA or Vulkan on Linux; Metal on macOS), verifies its checksum and installs the `ostt` CLI. When it finishes without an active model, it offers to download one.

Homebrew, AUR, `.deb` and `.rpm` packages are also available; see [Installation](https://ostt.ai/guide/installation).

## Quick Start

Choose a model. The **Local** tab of `ostt model` lists curated models with their download size, languages and hardware needs:

```bash
ostt model
```

Or from the command line:

```bash
ostt model local download parakeet-tdt-0.6b-v3
ostt model select parakeet/parakeet-tdt-0.6b-v3
```

Keep the model loaded in memory, so every transcription starts at once:

```bash
ostt daemon start       # Until you stop it or reboot
ostt daemon install     # Or as a login service (systemd or launchd)
```

Then record:

```bash
ostt                    # Record, transcribe, print to stdout
ostt -c                 # Copy to the clipboard
ostt --paste            # Paste into the focused app
ostt -o notes.txt       # Write to a file
ostt launch --paste     # Popup recorder, for a global hotkey
```

While recording, `Enter` stops and transcribes, `Space` pauses and resumes, and `Esc`, `q` or `Ctrl+C` cancels.

## Local Models

Every local model runs on OSTT's built-in [transcribe.cpp](https://github.com/handy-computer/transcribe.cpp) engine, on the CPU or the GPU. There is no Python runtime to install.

| Family | Good starting point | Download | Languages |
| --- | --- | ---: | --- |
| **Parakeet** (NVIDIA) | `parakeet/parakeet-tdt-0.6b-v3` | 706 MiB | 25 European languages, detected automatically |
| | `parakeet/parakeet-tdt-0.6b-v2` | 696 MiB | English |
| | `parakeet/parakeet-tdt_ctc-110m` | 130 MiB | English, for low-power laptops |
| **Whisper** (OpenAI) | `whisper/turbo` | 1.5 GB | Multilingual |
| | `whisper/turbo-q5_0`, `whisper/base` | 548 / 142 MiB | Multilingual, smaller |
| **Cohere Transcribe 2** | `cohere/transcribe-2.0`, `cohere/transcribe-2.0-nano` | 2.19 GiB / 504 MiB | 14 languages, detected automatically; batch only |
| **Regional** | `parakeet/pianissimo-sv`, `parakeet/pianissimo-da` | 706 MiB | Swedish, Danish ([Klang AI](https://ostt.ai/guide/pianissimo)) |
| | `whisper/kb-whisper-*`, `whisper/nb-whisper-*`, `whisper/fi-whisper-*` | 75 MiB to 2.9 GB | Swedish, Norwegian, Finnish |

Parakeet is fast on a CPU and a good default for European languages. Whisper covers more languages and takes a `language` hint and saved [keywords](https://ostt.ai/guide/commands#keyword). `ostt model list` shows the full catalog. Press `c` in `ostt model` to add a custom model from a Hugging Face page or a direct `.gguf` or `ggml-*.bin` URL.

Language and decoding settings are per model, saved in `~/.config/ostt/ostt.toml` or passed for one run:

```bash
ostt -m whisper/turbo --param language=sv -c
ostt model params whisper/turbo         # List the params a model takes
ostt transcribe speech.wav -m cohere/transcribe-2.0-nano --param transcript_style=clean
```

See [Local Models](https://ostt.ai/guide/local-models), [Choosing a Model](https://ostt.ai/guide/choosing-a-model) and [GPU Acceleration](https://ostt.ai/guide/gpu-acceleration).

## The Daemon

Loading a model takes from under a second to several seconds, depending on its size. The daemon loads the active local model once and keeps it in memory. Recording, the hotkey popup, `ostt transcribe` and `ostt retry` all use it when it holds the model they need, and load the model themselves when it does not.

```bash
ostt daemon start | stop | restart | status
ostt daemon install | uninstall     # Start at login
```

The daemon always serves the model selected in `ostt model`, and `ostt model` can start or stop it. See [Daemon Mode](https://ostt.ai/guide/daemon).

## Streaming

Streaming models transcribe audio as it arrives instead of after you stop. OSTT ships three families in the **Local Streaming** tab of `ostt model`:

| Model | Download | Languages |
| --- | ---: | --- |
| `parakeet/nemotron-3.5-asr-streaming-0.6b` | 717 MiB | 28 languages |
| `parakeet/nemotron-labs-unified-asr-0.6b` | 707 MiB | 25 European languages |
| `parakeet/nemotron-speech-streaming-en-0.6b` | 696 MiB | English |
| `moonshine/moonshine-streaming-tiny`, `-small`, `-medium` | 49 / 190 / 283 MiB | English |
| `voxtral/voxtral-mini-4b-realtime-q4`, `-q8` | 2.7 / 4.5 GB | 13 languages, GPU recommended |

Run them with the daemon, so a stream starts without loading the model first.

The terminal recorder (`ostt`, `ostt launch`) still records first and transcribes when you stop, even with a streaming model selected. Streaming happens through `ostt transcribe - --stream`, which reads 16 kHz mono 16-bit PCM on stdin and prints the text as JSON lines while you speak. Something has to capture the microphone and feed it in:

- **On Omarchy**, the [OSTT dictation plugin](https://ostt.ai/guide/plugins/omarchy) does this for you. It types the words into the focused app as they are recognized, or transcribes silently in the background and pastes the full text almost as soon as you stop.
- **From a shell**, pipe a recorder into OSTT and press `Ctrl+C` to finish:

  ```bash
  # Linux (PipeWire)
  pw-record --raw --rate 16000 --channels 1 --format s16 - | ostt transcribe - --stream --format jsonl
  # macOS (sox from Homebrew)
  sox -q -d -t raw -r 16000 -c 1 -b 16 -e signed-integer - | ostt transcribe - --stream --format jsonl
  ```

Each line is a `partial` event with the text so far, followed by one `final` event with the finished transcript. See [Streaming Transcription](https://ostt.ai/guide/streaming).

## Files, Stdin and Retry

```bash
ostt transcribe meeting.m4a -o meeting.txt
ostt transcribe - < recording.ogg
ostt transcribe - --input-format s16le --sample-rate 16000 < audio.pcm
ostt transcribe memo.wav --save-recording   # Keep the audio for ostt retry and replay
ostt retry -m whisper/large-v3        # Re-transcribe the last recording with another model
ostt retry 3 -c                       # Re-transcribe history item 3
```

OSTT reads WAV, AIFF, CAF, MP3, FLAC, Ogg Vorbis, Opus, M4A/MP4/MOV (AAC, ALAC), Matroska/WebM and ADTS AAC itself, and decodes and resamples them for local models. It needs no ffmpeg. With ffmpeg installed, it also reads formats such as AMR, WMA and Speex.

Recordings are saved with their transcripts. `ostt history` browses them and `ostt replay` plays one back.

## Processing

Processing actions transform a transcript before it is delivered: clean it up, translate it, turn it into a commit message, or run it through any shell command. You define them in `~/.config/ostt/ostt.toml`; the examples below use an action called `clean`.

```bash
ostt -p clean -c                          # Record, transcribe, clean, copy
ostt launch --paste -p                    # Popup that asks which action to run
ostt process clean                        # Process the latest transcript
ostt process 3 clean -o notes.md         # Process history item 3
ostt process clean --attach screen.png    # Send an image to the AI action too
echo "some text" | ostt process - clean   # Process text from stdin
ostt process add clean clean.toml         # Add an action to ostt.toml from a file
```

`ostt process add` is for programs that set up actions, or to share them. It reads the keys of a `[process.actions.<id>]` table as TOML or JSON, from a file or stdin, and leaves the rest of `ostt.toml` as it is. `--replace` changes an action that exists, and `ostt process show <id>` prints one as JSON.

An action runs either a bash command or an AI agent you already use: Claude Code, Codex, OpenCode, Gemini CLI, GitHub Copilot, Cursor and others (`ostt agent list` shows which are installed). Agents run with their tools switched off, in an empty working directory. If an action fails, the unprocessed transcript is delivered instead, so the words are never lost. See [Processing Actions](https://ostt.ai/guide/processing).

## Commands

| Command | What it does |
| --- | --- |
| `ostt` / `ostt record` | Record, transcribe and deliver the text (stdout, `-c`, `--paste`, `-o`) |
| `ostt launch` | Open the recorder in a popup terminal, for global hotkeys |
| `ostt transcribe <FILE \| ->` | Transcribe a file or stdin; `--stream` for live transcription |
| `ostt retry [N]` | Re-transcribe a saved recording, optionally with another model |
| `ostt replay [N]` | Play a saved recording |
| `ostt model` | Pick, download and manage models; `list`, `current`, `select`, `params`, `local download`, `local remove` |
| `ostt daemon` | Keep the active local model loaded; `start`, `stop`, `restart`, `status`, `install`, `uninstall` |
| `ostt history` | Browse transcription history |
| `ostt process [N] [ACTION]` | Run a processing action on a transcript, or on stdin with `-` |
| `ostt process add`, `show`, `list` | Add a processing action, show one or list them |
| `ostt agent` | List the AI agents processing actions can run, and their models |
| `ostt keyword` | Manage keywords that improve recognition of names and terms |
| `ostt replace` | Manage find-and-replace rules applied to every transcript |
| `ostt auth` | Save cloud provider API keys |
| `ostt paste` | Paste text from stdin into the focused app |
| `ostt config` | Open the config file; `list-devices` lists microphones |
| `ostt logs` | Show recent log entries |
| `ostt completions` | Generate or install shell completions |

Short aliases: `r` record, `t` transcribe, `l` launch, `rp` replay, `d` daemon, `h` history, `p` process, `k` keyword, `a` auth, `c` config. Run `ostt <command> --help` for options and examples, or see [Commands](https://ostt.ai/guide/commands).

## Scripting

OSTT is built to be called from other programs, which is how the desktop plugins use it.

- `--format json` on `ostt`, `transcribe` and `retry` prints the transcript with its model, history ID, processing result and timing as one JSON object.
- `--format json` on `model list`, `model current`, `process list`, `agent list`, `history list` and `keyword list` prints them as JSON. `ostt model local download <id> --format jsonl` reports download progress as JSON lines.
- With `--format json` or `jsonl`, errors are one JSON object on stderr with a stable `kind`, such as `model_not_downloaded` or `daemon_busy`.
- Exit status is `0` on success, `1` on failure, `2` for invalid arguments, and `3` when a processing action failed and the unprocessed transcript was delivered instead.

See [JSON Output](https://ostt.ai/guide/commands#json-output) and [Exit Codes](https://ostt.ai/guide/commands#exit-codes) for the fields.

## Cloud Models

Cloud models are optional. Save an API key with `ostt auth` and pick a model in the **Cloud** tab of `ostt model`, or use one for a single run:

```bash
ostt -m deepgram/nova-3 -c
ostt transcribe interview.mp3 -m openai/gpt-transcribe --param languages=en,sv
```

Supported providers are OpenAI, Deepgram, Groq, DeepInfra, AssemblyAI, Berget (including Klang's Swedish Pianissimo), ElevenLabs and Mistral. Recordings for cloud models are saved as Ogg Opus at 24 kbit/s; set `output_format` to change that. Command-line tools and OpenAI-compatible HTTP endpoints can be added as [external engines](https://ostt.ai/guide/external-engines). See [Cloud Models](https://ostt.ai/guide/cloud-models) and [Providers and Models](https://ostt.ai/reference/providers).

## Hotkeys and Platforms

| Hotkey | Command | Action |
| --- | --- | --- |
| `Alt+Space` | `ostt launch --paste` | Dictate into the focused app |
| `Alt+Ctrl+Space` | `ostt launch --paste -p` | Dictate, then choose a processing action |

These are suggestions; bind them in your desktop's keyboard settings.

On Omarchy 4, the installer sets up `Alt+Space` dictation for you. For other desktops, see the setup guides for [macOS](https://ostt.ai/guide/platforms/macos), [Omarchy / Hyprland](https://ostt.ai/guide/platforms/hyprland), [GNOME](https://ostt.ai/guide/platforms/gnome) and [KDE Plasma](https://ostt.ai/guide/platforms/kde), and [Dictation Plugins](https://ostt.ai/guide/plugins) for the Omarchy plugin.

## Development

```bash
git clone https://github.com/kristoferlund/ostt.git
cd ostt
scripts/check.sh                       # fmt, Clippy and tests, as in CI
git config core.hooksPath .githooks    # Run the checks before every push
cargo build --profile dist --locked    # Release build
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
