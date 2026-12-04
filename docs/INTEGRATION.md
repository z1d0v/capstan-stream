# capstan-stream and Capstan: the boundaries

capstan-stream is a separate package with its own repository, version and user service. Capstan's core packages
(capstan-sys, capstan-platform, capstan-audio, capstan-mpd, ...) do not depend on it and contain no streaming code.
Removing capstan-stream leaves Capstan exactly as it was. It touches Capstan only through generic interfaces:

| Interface | Owner | What capstan-stream does with it |
|---|---|---|
| `/run/capstan/playback.d/` | capstan-sys (>= 0.6.0-9.4), generic for any non-MPD player | Keeps one entry, `capstan-stream` (first line = its PID), while playing/buffering, and while paused for as long as it still holds the DAC (30 s). capstan-sys holds off auto-suspend while a live PID is listed. Removed on stop, on SIGTERM, and by `capstan-stream cleanup` (ExecStopPost) after a crash. Without the directory there is simply no hold. It never uses `/run/capstan/idle-inhibit` (that also stops the screen timeout). |
| MPD protocol | MPD (unchanged) | Reads `status`/`outputs`; sends `pause 1` if MPD plays; `stop` only if a paused MPD still holds the device (e.g. `always_on`). Waits in `idle player` and stops streaming if MPD starts playing. Never changes MPD's outputs, queue or config, never resumes MPD. |
| `/run/capstan/audio.sock` | capstan-audio (>= 0.7.0-5), group `audio` | Right before the DAC is opened (after MPD let go; also on a resume within the pause grace) one request, `{"cmd": "wake", "reason": "capstan-stream pid N #k"}`. The daemon answers after the wired route is re-applied (~0.25-0.4 s from idle standby, ~ms when awake); a real wake gets the same 50 ms settle MPD gets, then the output opens. Best-effort: missing socket, no permission, an error or no answer within 1.5 s logs one line and opens as before. `CAPSTAN_STREAM_DAC_WAKE=0` turns it off, `CAPSTAN_AUDIO_SOCK` points elsewhere. `capstan-stream dac-wake` sends just the request (plays nothing). |
| ALSA `hw:imxaudiocxd3778,0` | kernel | Opened only after `/proc/asound/.../pcm0p/sub0/status` says `closed`; non-blocking open, EBUSY retried 1.5 s then reported as "audio device busy". Exact track rate or an error, no resampling. Never touches mixer controls, the DAC volume table (std stays std; CEW is never applied) or the jack routing. |
| `/usr/bin/capstan-dsp` | capstan-dsp (>= 0.7.0-2 for the track description and DSEE) | `--output auto`: if MPD's `dsp` output is enabled (an effect is on), PCM is piped to capstan-dsp like MPD does; otherwise straight to the DAC (bit-perfect). With the stream DSEE setting on, a 44.1/48 kHz stereo track also goes through capstan-dsp (DSEE only); hi-res and everything else stays bit-perfect. capstan-dsp is always told the stream's own track (`CAPSTAN_DSP_TRACK`, `_SUFFIX`, `_KBPS`: rate, bits or `f` for lossy, channels, codec, lossy bitrate) so MPD's paused song decides nothing, and capstan-stream's DSEE setting (`CAPSTAN_DSP_SET=dsee=on\|off`, over the local chain config: the local playback's DSEE switch does not apply to streams). If MPD plays to Bluetooth, streaming refuses with a clear error (wired DAC only for now). |
| `$XDG_RUNTIME_DIR/capstan-stream/` | capstan-stream | `stream.json` (status incl. `pid`, `device_held`, `services_rev`), `stream.sock` (0600 control socket), `stream-cover.jpg`. `{"cmd":"services"}` on stream.sock answers `{"ok":true,"services":{"tidal":{"signed_in":bool,"offline":bool,"error":null\|"auth_expired"\|"network"\|"unavailable"\|"config"},"qobuz":{...}},"services_rev":N}`: booleans and fixed codes only, no network, well under 10 ms. `services_rev` (also in stream.json) goes up on any sign-in, sign-out or offline change. Capstan's Home and `capstan-stream-ui` use this and never read ~/.config/capstan-stream. Settings: `{"cmd":"get_settings"}` and `{"cmd":"set_settings","dsee":true\|false,"quality":{"tidal":"hi_res"\|"cd"\|"lossy","qobuz":...}}` (any subset) both answer `{"ok":true,"settings":{"dsee":bool,"quality":{"tidal":"hi_res","qobuz":"hi_res"}},"settings_rev":N}`; `quality` is what a play request without its own `quality` uses (a bad value: `{"ok":false,...,"error":"..."}`); `settings_rev` is also in stream.json and goes up on every change; a change applies from the next track. stream.json's `dsee_active` is true while the current track goes through DSEE. The settings live in `$XDG_STATE_HOME/capstan-stream/settings.json` (`~/.local/state/capstan-stream/`, `CAPSTAN_STREAM_STATE_DIR`), never in the sessions directory. Accounts (in-app sign-in, see below): `account`, `login_start`, `login_cancel`, `logout`. |
| capstan-player UI | capstan-ui (optional) | If capstan-stream's `stream.json` exists and its PID is alive, the player shows the stream (gold TIDAL/QOBUZ badge) and routes play/pause/next/prev (screen and hardware keys via MPRIS) to `stream.sock`. Without capstan-stream nothing changes. |

## Known limits

- DSEE on streams follows the stream's own setting only (off by default), not the local playback's DSEE switch.
- The low-power (Cortex-M7) output is not used for streams.

## Accounts over stream.sock (in-app sign-in)

All four answer the same shape (an error is the usual `{"ok":false,"status":{...},"error":"..."}`):

```
{"ok":true,
 "accounts":{"tidal":{"signed_in":true,"offline":false,"error":null,
                      "display_name":"listener@example.com","login":null},
             "qobuz":{"signed_in":false,"offline":false,"error":null,"display_name":null,
                      "login":{"state":"signing_in"}}},
 "services_rev":N,"account_rev":M}
```

- `{"cmd":"account"}` (or `login_status`): local only, answers in well under 10 ms. `display_name` is the account's
  name for "Signed in as" (TIDAL: username, usually the e-mail; Qobuz: display name); null until known. A session made
  by the CLI gets its name fetched in the background; `account_rev` goes up when it arrives.
- `{"cmd":"login_start","service":"tidal"}`: device-code sign-in. `login.state` goes `starting` -> `waiting` (with
  `user_code`, `verification_uri`, `verification_uri_complete`, `expires_in` seconds left) -> `signed_in`, or `failed`
  with `error` `expired`\|`denied`\|`auth`\|`network`\|`unavailable`\|`config`. Needs a device-code (v1) app config;
  a browser-redirect app config answers `ok:false` (sign in with `capstan-stream tidal login` instead).
- `{"cmd":"login_start","service":"qobuz","email":"...","password_md5":"<32 hex>"}`: Qobuz has no device flow, so the
  client sends the MD5 hex of the password (what Qobuz's login takes; a `password` field is refused). It is used for
  one login call and dropped: never stored, logged or echoed. `signing_in` -> `signed_in` or `failed`
  (`auth` = wrong e-mail or password).
- `{"cmd":"login_cancel","service":"..."}` ends a running login (`cancelled`).
- `{"cmd":"logout","service":"..."}` stops that service's playback and removes its session and cached name.
- `account_rev` (also in stream.json) goes up on every login step and name change; `services_rev` on sign-in/out.
  Replies never carry a token, refresh token, app secret, user id or upstream error text. Display names are cached in
  `~/.local/state/capstan-stream/accounts.json` (`0600`).
