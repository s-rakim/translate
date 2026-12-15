# Live Translate

A see-through overlay for Windows that translates what you type, as you type,
and types the translation into whatever app you're working in: Word, Google
Docs, Outlook, a chat box, anything with a text cursor. It works like the
translate button on Google's phone keyboard, but for your PC.

![overlay](docs/overlay.png)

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

## Setup (once)

You need Python 3.10 or newer. In this folder, create a virtual environment:

```powershell
py -3.12 -m venv .venv
```

Then install the two dependencies (Qt for the window, httpx for HTTP/2):

```powershell
.venv\Scripts\python -m pip install -r requirements.txt
```

## Start it

Double-click **LiveTranslate.bat**, or run:

```powershell
.venv\Scripts\pythonw run.pyw
```

A tray icon (blue **A文**) appears; click it to show or hide the overlay.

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

## Settings (⋯ menu)

- **Translation service**: Google (free, no key, the default) or DeepL (needs
  a free or paid API key from deepl.com; set it with *Set DeepL API key…* or
  the `DEEPL_API_KEY` environment variable).
- **Split at sentence ends**: finished sentences are locked in, so less text
  is ever retyped. On by default.
- **Opacity**.
- The ⇄ button swaps the languages (with *Detect language*, it uses the
  detected one).

Settings are saved in `%APPDATA%\LiveTranslate\config.json`, with a log next
to it. `debounce_ms` (default 30) is how long to wait after a keystroke
before translating, and `keep_connection_warm` (default on) sends a tiny
request every 45 seconds so the connection stays open.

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
- The Google endpoint is Google's free web endpoint, not the paid Cloud
  Translation API, so very heavy use may be rate-limited. The app slows down
  on its own if that happens.

## Development

Run the tests:

```powershell
.venv\Scripts\python -m pytest
```

| File | What's in it |
|---|---|
| `livetranslate/engine.py` | Segments, newest-result-wins logic, the backspace/type diff (no Windows or Qt code, fully unit-tested) |
| `livetranslate/translators.py` | Google and DeepL clients, HTTP/2 client, cache, request pool |
| `livetranslate/win32.py` | Keyboard and mouse hooks, `SendInput`, window helpers (ctypes) |
| `livetranslate/keys.py` | Key codes, dead-key composition, keystroke plan |
| `livetranslate/overlay.py` | The translucent window |
| `livetranslate/app.py` | Wires it all together; tray icon; `main()` |

## Ideas for next

- **Screen translate**: hotkey, drag a box around any part of the screen, read
  the text with Windows' built-in OCR, and draw the translation over it.
- **Offline engine** for no network delay at all.
