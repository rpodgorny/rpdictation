# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [0.5.0] - 2026-12-22

### Changed
- Error notifications show the underlying cause, e.g. the network error
  behind a failed request to a transcription provider.

### Fixed
- Recording no longer hangs when the audio input never opens (e.g. PipeWire
  without WirePlumber): it gives up after 3 seconds and shows the error in a
  notification.
- `stop` and `toggle` reach an instance that is still starting up, so pressing
  the key again stops it instead of starting another recording.

## [0.4.0] - 2026-12-07

### Added
- `--input-device` option: a comma-separated list of input devices tried in
  order. Defaults to `pipewire,pulse,default`.

### Changed
- HTTPS uses rustls with bundled root certificates instead of the system
  OpenSSL, so building no longer needs OpenSSL and CAs added only to the
  system trust store are no longer trusted.

### Fixed
- Recording no longer fails with "The requested device is no longer
  available" when another app (e.g. a browser video call) is using the
  microphone. rpdictation now records through PipeWire or PulseAudio
  before falling back to the ALSA default, which can be the raw sound card
  held exclusively by PipeWire.
- Audio sent to the Google provider is now a valid FLAC stream. Previously
  the last frame was padded, so the file held more samples than its header
  declared.

### Security
- Updated h2, rustls, rustls-webpki, serde_json, url, anyhow and tokio to
  address RUSTSEC-2026-0258, -0285, -0346, -0348, -0349, -0382, -0649,
  -0650, -0592, -0190 and -0386.
- Replaced flacenc, whose heapless 0.8 dependency carries nine unsoundness
  advisories (RUSTSEC-2026-0574 to -0582), with flac-codec, and moved nix
  to 0.32 to drop the unmaintained pin-utils.

## [0.3.0] - 2026-05-12

### Fixed
- `--paste` mode now preserves the user's existing clipboard. The current
  CLIPBOARD and PRIMARY selections (including non-text MIME types) are
  snapshotted before the transcription is written, and restored after the
  Shift+Insert paste has been consumed by the target window. An originally
  empty selection is cleared via `wl-copy --clear` rather than left holding
  the transcription.

### Security
- Updated `rustls-webpki` to 0.103.13 to address RUSTSEC-2026-0104
  (reachable panic in CRL parsing).

## [0.2.0] - 2026-04-15

### Added
- `--paste` flag that inserts transcribed text via `wl-copy` + Shift+Insert
  instead of direct typing. Works around `wtype`'s broken keymap handling on
  Niri and `ydotool`'s diacritic stripping. Non-English languages implicitly
  enable it.

### Fixed
- Leading and trailing whitespace returned by some providers is now stripped
  centrally, so display, typing, and paste paths all see clean text.

## [0.1.0] - 2026-04-15

Initial release. RPDictation is a lightweight Linux speech-to-text tool that
records from your microphone and transcribes via one of several cloud providers.

### Added
- Real-time audio recording from the default microphone, kept entirely in
  memory (no temporary WAV on disk).
- Transcription via four providers: OpenAI Whisper, Mistral Voxtral, Groq
  Whisper, and Google's Chromium Speech API (free, no API key required).
- Provider fallback chain: `--provider` accepts a comma-separated list and
  retries the next entry on failure, so a flaky API or transient outage
  doesn't cost a dictation.
- Auto-detected provider chain when `--provider` is omitted: built from every
  provider whose API key is available, ordered cheapest-first (Groq, OpenAI,
  Mistral), with Google always appended as the final fallback.
- Multiple ways to stop a recording: press Enter, `rpdictation stop`,
  `rpdictation toggle`, SIGUSR1, FIFO command, or clicking the desktop
  notification.
- Optional text insertion into the focused application via `--typer=wtype`
  or `--typer=ydotool`, with an `--enter` flag to press Enter after typing.
- `--track-window` flag that remembers the window focused when recording
  started and restores focus there before typing (Niri compositor).
- Desktop notifications showing recording duration, size, and transcription
  status, including error notifications when a provider fails.
- Cost tracking and reporting for paid providers (OpenAI, Mistral).
- Configuration via `.env` file or plain environment variables.

### Security
- Uses `reqwest` 0.12 to avoid the unmaintained `rustls-pemfile` 1.x chain.
- Uses `bytes` 1.11.1 to pick up the fix for RUSTSEC-2026-0007.
