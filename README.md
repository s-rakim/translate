# Live Translate

A see-through overlay for Windows that translates what you type, as you type,
and types the translation into whatever app you're working in: Word, Google
Docs, Outlook, a chat box, anything with a text cursor.

<img src="docs/overlay.png" width="540" alt="The overlay: English typed on top, the Spanish translation below">

## How it works

1. Click into Word or Docs where you want the translation to go.
2. Press **Ctrl+Alt+T** (or click **OFF** so it turns **ON**).
3. Type in your own language. Your keys go to the overlay, not the document:
   the top half shows what you typed, the bottom half shows the translation.
4. The translation is typed into your document as you go. When it changes
   (because a later word changes the meaning), only the end that changed is
   fixed with backspaces.
5. Press **Ctrl+Alt+T** again to go back to normal typing.

The app you're typing into keeps the keyboard focus the whole time, and
clicking the overlay never steals it.

## Build it (once)

It's written in Rust (the Windows side, translation and the Claude add-on)
with a TypeScript overlay drawn by WebView2, which Windows 10 and 11 already
have. You need:

- **Rust**: from <https://rustup.rs>. No administrator rights are needed. The
  default (MSVC) toolchain needs Microsoft's C++ Build Tools; the GNU
  toolchain doesn't:
  `rustup-init.exe -y --default-host x86_64-pc-windows-gnu --profile minimal`
- **Node.js**: for the TypeScript compiler, from <https://nodejs.org>.

Then, in this folder:

```powershell
.\build.ps1
```

It installs TypeScript locally (`npm install`), sets up the one extra tool
the GNU toolchain needs (LLVM's `dlltool`, from the official `llvm-tools`
component), and builds `target\release\LiveTranslate.exe`. Add `-Debug` for
a debug build in `target\debug`.

Two notes for the GNU toolchain, both handled for you:

- **dlltool**: crates that call Windows through `raw-dylib` (`windows-link`,
  used by `windows-sys`) need a `dlltool` that works without an
  assembler. LLVM's does: it is `llvm-ar.exe` copied under the name
  `dlltool.exe` into `%USERPROFILE%\.cargo\gnu-tools`, which `build.ps1` puts
  on `PATH`.
- **WebView2Loader.dll**: a GNU build loads WebView2's loader from a DLL,
  which has to sit next to the exe; `build.ps1` copies it there. (With the
  MSVC toolchain it is linked into the exe. The download on the Releases page
  is built that way, so it is a single file.)
- **lld**: `.cargo\config.toml` links with `rust-lld` (it ships with Rust)
  instead of MinGW's GNU `ld`. GNU `ld` leaves some import slots empty when it
  mixes the import libraries LLVM's dlltool makes with MinGW's own, and the
  program then crashes before `main`. `build.ps1` passes the full path of
  `rust-lld.exe` from your toolchain, so it doesn't need to be on `PATH`.

## Start it

The easy way: download `LiveTranslate.exe` from the
[Releases](https://github.com/s-rakim/translate/releases) page and run it. It's
a single file you can put anywhere. A tray icon (blue **A文**) appears; click it
to show or hide the overlay.

If you built it yourself, run `target\release\LiveTranslate.exe`. A GNU build
needs the `WebView2Loader.dll` next to it, so move both together.

## Keys while translation is on

| Key | What it does |
|---|---|
| Ctrl+Alt+T | Turn live translation on/off |
| Letters, numbers, punctuation | Go into the overlay and get translated |
| Backspace / Ctrl+Backspace | Delete a character / word in the overlay (the document follows). With nothing left in the overlay it works on the document as normal |
| Enter | New line, in both the overlay and the document |
| Esc | Finish the current text (locks it in) |
| Ctrl+V | Paste text into the overlay to translate it |
| Arrows, Home/End, Tab, Ctrl+shortcuts, clicking | Go to the document as normal; what's already typed is locked in first |

Accented letters typed with dead keys (´ ` ^ ~ ¨ on international layouts)
and AltGr characters work.

## Settings (⋯ button)

- **Translation service**: Google (free, no key, the default) or DeepL (needs
  a free or paid API key from deepl.com, or the `DEEPL_API_KEY` environment
  variable).
- **Split at sentence ends**: finished sentences are locked in, so less text
  is ever retyped. On by default.
- **Autocorrect typos**: when you finish a word that is clearly misspelled
  ("teh", "recieve"), it is fixed in the overlay and in the translation.
  Pressing Backspace right after a fix puts your word back, and that word is
  then left alone. On by default.
- **Underline mistakes**: words that look wrong but weren't changed get a
  wavy underline; hover it to see the suggestion. Autocorrected words get a
  dotted blue underline. On by default.
- **Opacity**.
- Clicking a language opens a list you can search by typing (the keys go to
  the list, not to your document); ⇄ swaps the languages.

Settings are saved in `%APPDATA%\LiveTranslate\config.json`, with a log next
to it. API keys are stored encrypted for your Windows account (DPAPI), never
in plain text. `debounce_ms` (default 30) is how long to wait after a
keystroke before translating, and `keep_connection_warm` (default on) sends a
tiny request every 45 seconds so the connection stays open.

## Claude add-on (optional)

With your own Anthropic API key, Claude can check each sentence once you
finish it:

- Google still does the live, word-by-word translation, so typing is just as
  fast. When a sentence ends (`.`, `!`, `?` or Enter), Claude gets the
  sentence, Google's draft and a little earlier text for context.
- If Claude's translation is better, the sentence is quietly replaced in your
  document. It also reports spelling, grammar, punctuation and word-choice
  mistakes in what you typed, which are underlined in the overlay.
- A line break is typed only after that line has been checked, so Enter in a
  chat app never sends an unchecked sentence. If Claude takes longer than
  `llm_timeout_ms` (default 6 s) or fails, Google's translation stays.

Turn it on in Settings under **Claude add-on**: switch on **Polish with
Claude** and paste your key (create one at console.anthropic.com → API
keys). You can switch it off at any time; the key stays saved until you
remove it. Choose the model there too: Claude Opus 5.5 (default, best),
Sonnet 5.5 or Haiku 5.5 (fastest and cheapest). Requests use low effort and,
for Opus and Sonnet, Anthropic's server-side fallback, so a declined request
is retried on another model instead of failing. Usage is billed to your
Anthropic account. Only the key you enter in Settings is used, never the
`ANTHROPIC_API_KEY` environment variable, so nothing is billed by surprise.

## Speed

Translation time is mostly one network round trip to the translation
service, so the app avoids everything else:

- **One HTTP/2 connection kept open.** Opening a new HTTPS connection costs
  3 round trips (1.5–2 s on a slow link); a warm one costs 1.
- **Many requests at once on that one connection.** Measured on a slow link:
  4 parallel requests took 0.44 s total with HTTP/2, versus 2.2 s with
  HTTP/1.1, where each extra request opened its own connection.
- **Newest text wins.** A request that newer text has already overtaken is
  never sent, and an older reply never overwrites a newer one.
- **Cache.** Typing a space, backspacing or retyping a word reuses an earlier
  answer instantly.
- **Instant typing.** The whole correction (backspaces + new text) goes to
  Windows in one `SendInput` call.
- If Google drops a busy connection, the request is retried immediately on a
  new one instead of waiting.

The response time of the last translation is shown in the overlay's corner.

## Limits

- **Apps running as administrator** can't receive typed text from a normal
  app (a Windows rule). Run Live Translate as administrator too, if needed.
- **Chinese/Japanese/Korean input methods** (IME) can't be used to type the
  source text; paste it with Ctrl+V instead.
- **AutoCorrect that changes length** in Word or Docs (for example `--` →
  `—` or `(c)` → `©`) can throw off later corrections by a character.
  Same-length changes such as smart quotes or capitalizing are fine.
- A line break is typed only once that line's final translation is in, so
  Enter in a chat app never sends a half-finished translation.
- If you click elsewhere before the last translation arrives, the last few
  words may not get typed. Wait for the bottom half to catch up.
- Turn translation off before typing passwords: while it's on, everything
  you type is sent to the translation service.
- Autocorrect and underlines come from Google's spelling suggestions, so
  they cover what Google recognizes; the Claude add-on also finds grammar
  mistakes.
- The Google endpoint is Google's free web endpoint, not the paid Cloud
  Translation API, so very heavy use may be rate-limited. The app slows down
  on its own if that happens.

## Development

Run the tests (the `live` tests use the internet, so they only run when
asked):

```powershell
.\build.ps1 -Test
cargo test --test live -- --ignored
```

The engine, controller, translator and Claude add-on tests don't need
Windows: the overlay, tray and hooks are behind `cfg(windows)`, so on Linux or
macOS `npm install`, then `cargo test --lib` and `npm run check:ui`, run
everything except the Win32 parts. To check that the Windows code still
compiles from there: `rustup target add x86_64-pc-windows-gnu`, then
`cargo check --target x86_64-pc-windows-gnu --all-targets`.

Every push to `main` is built and tested on Windows by GitHub Actions
(`.github/workflows/windows.yml`), with both the MSVC and the GNU toolchain.
Each exe is also started once from an empty folder, with only Windows' own
folders on `PATH`, to check that it runs on its own and the overlay comes up.
To publish a release, create one on the repository's Releases page with a new
tag such as `v0.3.0` (or push that tag). The MSVC build is then attached to
it as `LiveTranslate.exe`.

For an end-to-end test, a debug build started with the environment variable
`LIVETRANSLATE_TEST_INPUT=1` treats simulated keystrokes (from a script using
`SendInput`) as if you had typed them. Release builds ignore it.

| File | What's in it |
|---|---|
| `src/engine.rs` | Segments, newest-result-wins logic, the backspace/type diff, autocorrect, underlines and Claude polish bookkeeping (no Windows code, fully unit-tested) |
| `src/controller.rs` | Keys, timers, focus handling, settings and the overlay's state; talks to Windows only through a `Platform` trait, so it is tested with a fake desktop |
| `src/translators.rs` | Google and DeepL clients, HTTP/2 client, cache, request pool |
| `src/llm.rs` | The Claude add-on (Messages API with structured output) |
| `src/win32.rs` | Keyboard and mouse hooks, `SendInput`, window helpers, DPAPI, the tray icon picture |
| `src/keys.rs` | Key codes, dead-key composition, keystroke plan |
| `src/app.rs` | The window, WebView, tray icon and event loop |
| `ui/` | The overlay page: `index.html`, `style.css` and `src/app.ts` (compiled by `build.rs`) |

## Ideas for next

- **Screen translate**: hotkey, drag a box around any part of the screen, read
  the text with Windows' built-in OCR, and draw the translation over it.
- **Offline engine** for no network delay at all.
