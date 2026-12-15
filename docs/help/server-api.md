---
title: Server API
summary: Every HTTP route the server answers, who may call it, and how authentication, the CSRF guard and the activity log work.
audience: admin
order: 85
---

The desktop window, phones and tablets all use the same HTTP API, served by one axum router (`server::router` in `crates/core/src/server.rs`, plus `extra_routes` in `crates/core/src/lib.rs`). The UI calls it through `api()` in `ui/src/lib/api.ts`.

## Which cookbook

The app can serve several [cookbooks](#/settings/help/cookbooks). Every route that reads or writes a cookbook takes it from the query, `?book=<id>` (the `Bk` extractor in `server.rs`); `api()`, `fileUrl()` and the change stream add it for the tab's cookbook (`inBook` in `api.ts`). Without one, a request goes to the first cookbook the device may see. An id that isn't open, or a Mac-only cookbook asked for on a network listener, is `404`, never another cookbook, so a page left open on a removed cookbook can't save into a different one. Ids are hex; the cookbook from before cookbooks is `1`.

## Roles

Every request gets a role from `auth::identify`. Roles are ordered, so a higher one may do everything a lower one may.

| Role | Who |
|---|---|
| Admin | the desktop window: the loopback listener plus the per-launch `recipes_admin` cookie |
| Writer | a device signed in as a person **while a family PIN is set** |
| Reader | everyone else who reaches a listener: signed-in devices while no PIN is set, and devices not signed in |

Separately from the role, the request carries **who** is asking (`Who`): the desktop window is the built-in "Admin" (or the person chosen as Editing as), a signed-in device is its person, anyone else is nobody. The whiteboard and the activity log use this.

Reading needs no sign-in at the API level; the UI shows its sign-in screen first. A role check that fails answers `403` with "only the desktop app can do this" or "editing needs the PIN: set one in the Recipes app on the Mac".

## Sessions

| Cookie | Set by | Listener |
|---|---|---|
| `recipes_admin` | `GET /auth?k=<launch token>` | loopback only; the token changes at every launch |
| `__Host-recipes` | `POST /api/session` | HTTPS (Secure, HttpOnly, SameSite=Strict, 400 days) |
| `recipes_session` | `POST /api/session` | plain HTTP (HttpOnly, SameSite=Strict, 400 days) |

A session cookie is `<expiry>.<PIN generation>.<person id>.<HMAC-SHA256 signature>`, signed with `cookie.key` from the data folder. It stops working when it expires, when the PIN is changed or removed (the generation goes up), or when the person is removed. Wrong PINs are rate limited per address and in total (`429`). Details are on [Home network](#/settings/help/home-network).

## The guard

`auth::guard` wraps every route, in this order:

1. **Host check.** The `Host` (or HTTP/2 `:authority`) must be `127.0.0.1:<port>` / `localhost:<port>` on loopback, or `recipes.local` / one of the Mac's private IPs on the home network. Otherwise `421 unknown host`. This blocks DNS rebinding.
2. **CSRF check**, for every method except GET, HEAD and OPTIONS:
   - the header `X-Recipes: 1` must be present, else `403 missing X-Recipes header`;
   - if an `Origin` header is sent, its host must equal the request's host, else `403 cross-origin request refused`.
3. **Role and person** are attached to the request (`Caller`, `Who`).
4. After the handler: a successful write by a known person goes to the activity log (below), and every response gets `X-Content-Type-Options: nosniff` and `Referrer-Policy: same-origin`.

Request bodies are limited to 30 MB, responses are compressed (gzip, brotli), and errors are JSON `{"error": "…"}` except for the guard's and the role check's plain-text answers.

## Routes

"Anyone" means anyone who passes the host check. "Signed in" means the request names a person: a signed-in device, or the desktop window.

### Session and sign-in

| Method | Path | Purpose | Who |
|---|---|---|---|
| GET | `/api/ping` | Answers `ok` (used to probe for HTTPS) | anyone |
| GET | `/api/session` | Role, person, whether a PIN is set, AI on, the Mac's calendar on (switched on with at least one calendar ticked), shell available, version, whether the first-start setup is pending, `accent` and `group` (shown before signing in), and `books` `[{id, name}]`: the cookbooks this device may open, in order (on a network listener, without the Mac-only ones) | anyone |
| POST | `/api/session` | Sign in `{name, full_name, pin}`: adds the person if the name is new (then `full_name` is required), checks the PIN when one is set, records the device, sets the session cookie | anyone |
| DELETE | `/api/session` | Sign out (clears the cookie) | anyone |
| GET | `/auth?k=<token>` | Exchanges the launch token for the admin cookie and redirects to `/` | loopback only |

### A cookbook (`?book=`)

| Method | Path | Purpose | Who |
|---|---|---|---|
| GET | `/api/vault` | The whole index (files, folders, folder icons and colours) as JSON, with an ETag (`304` when unchanged). A `.md` under `attachments/originals/` is kind `other`, not a note | Reader |
| GET | `/api/events` | Server-sent events: `vault` (new index ETag of this cookbook only), `messages` (whiteboard changed), `made` (a meal was logged), `users` (someone's name, favorites or picture changed), `update` (the background check has a new version ready, desktop app) | Reader |
| GET | `/api/files/{path}` | One file, with an ETag. Files that aren't notes, images or PDFs, and SVGs, are sent as downloads with `Content-Security-Policy: sandbox` | Reader |
| PUT | `/api/files/{path}` | Write a file. Needs `If-Match: "<etag>"` (overwrite) or `If-None-Match: *` (create only), else `428`; a mismatch is `409` with the current ETag. `?unique=true` picks a free name. Notes are limited to 2 MB. The old version is kept in `.trash/versions/` first | Writer |
| DELETE | `/api/files/{path}` | Move a file or folder to the trash; returns its `trash_id` | Writer |
| POST | `/api/fs/move` | Rename or move `{from, to}`; `409` if the target exists (a change of letter case only is allowed) | Writer |
| POST | `/api/fs/mkdir` | Create a folder `{path}` | Writer |
| PUT | `/api/folders` | Replace `.folders.yaml` (folder icons and colours) with the body, up to 256 KB | Writer |
| GET | `/api/trash` | List the trash | Writer |
| POST | `/api/trash/restore` | Restore `{id}`; returns the restored path | Writer |
| DELETE | `/api/trash` | Empty the trash | Admin |
| GET | `/api/ingredients` | The ingredient catalogue and the known units, with an ETag | Reader |
| GET | `/api/foods` | The nutrition table `{source, foods: {key: food or null}, own: [key…]}`, with an ETag: USDA values per 100 g (`n`), grams per ml (`ml`) and per item (`g`); `own` = keys looked up or chosen on this Mac | Reader |
| GET | `/api/foods/search?q=` | USDA Foundation and SR Legacy foods matching `q` → `[{fdc, name, kind}]`; `400` without a USDA key | Admin |
| PUT | `/api/foods/{key}` | Count an ingredient as USDA food `{fdc}`, or leave it out with `{fdc: null}` | Admin |
| DELETE | `/api/foods/{key}` | Undo a lookup or choice (back to the shipped table; looked up again) | Admin |

Paths are relative to the cookbook's folder, `/`-separated, without `..` or dot components (`VaultPath`).

### Import

Import runs as a job: start it, poll its status, then save. Nothing is written until save, except a file kept as a view-only recipe. See [Importing](#/settings/help/importing).

| Method | Path | Purpose | Who |
|---|---|---|---|
| POST | `/api/import/url` | Start importing a web page `{url}`; returns `202 {job}`. The page's WP Recipe Maker or JSON-LD recipe data is saved as `attachments/originals/<title>.json` with the recipe. Routes, in order, until one gives recipe data with ingredients and steps: `http` (the app's client, then `/usr/bin/curl`), `browser` (the desktop app's hidden WebKit view), `archive` (the Internet Archive's newest copy, when nothing live came back), `person` (the import window shown at the Mac). `{only}` runs one route: Admin only. An address that is a file (PDF, Word…) is read as that file | Writer |
| POST | `/api/import/file` | Upload a file (multipart): starts a job, or with mode `keep` saves a PDF or photo as a view-only recipe. Every converted file is kept as the original (pasted text as `<title>.txt`). With `vault_path` the file is already in the folder: it isn't copied, and moves under `attachments/originals/` on save | Writer |
| POST | `/api/import/from-vault` | Convert a PDF already in the recipes folder `{path}` into an editable draft; on save the PDF moves under `attachments/originals/` | Writer |
| POST | `/api/import/check` | Check a draft `{markdown}` and return warnings (`issues`) | Writer |
| GET | `/api/import/{job}` | Job status: `running`; `failed` with `error` and `reason` (`offline`, `gone`, `blocked` or empty); `waiting` (a page that needs a person, started on another device); or the draft, whose `via` is `{route, date}` when it wasn't read by a plain download | Writer |
| GET | `/api/import/waiting` | Imports from other devices waiting for someone at the Mac `[{job, url, book}]` | Admin |
| POST | `/api/import/{job}/open` | Open a waiting import's page in the import window; the device that started it gets the draft | Admin |
| GET | `/api/import/{job}/image/{i}` | One candidate image of the draft | Writer |
| POST | `/api/import/{job}/save` | Save the draft `{folder, name, markdown, images, cover}` with its images and original | Writer |
| DELETE | `/api/import/{job}` | Cancel and forget the job | Writer |

### Settings (desktop only)

| Method | Path | Purpose | Who |
|---|---|---|---|
| GET | `/api/settings` | `cookbooks` `[{id, name, path, missing, mac_only, git}]` (`git`: that cookbook's sync status), PIN set, AI settings and whether a key is saved, sharing and its status, keep awake, open at login, GitHub status, Editing as, `calendar` `{enabled, calendars}`, `accent` (`#rrggbb` or null), `group` `{kind, name}` | Admin |
| PUT | `/api/settings` | Change any of `ai`, `calendar`, `lan`, `keep_awake`, `setup_done`, `editing_as` (`""` for nobody), `updates` (`notify`, `download` or `install`), `accent` (`#rrggbb`, or `""` for the built-in purple; anything else is `400`), `group` `{kind: family|friends|team|other, name}` (name trimmed, at most 60 characters); starts or stops sharing as needed; returns the settings | Admin |
| POST | `/api/cookbooks` | Open folder `{path}` as a new cookbook, at once; returns `{id}`. `400` when the folder is missing, is or is inside or holds another cookbook or the data folder, or has a name another cookbook has | Admin |
| PUT | `/api/cookbooks/{id}` | `{mac_only?}`; `{path?}` serves the cookbook from that folder instead (moved, or set up for the first time) and turns its GitHub sync off | Admin |
| DELETE | `/api/cookbooks/{id}` | Stop serving it (its folder is left as it is) and delete its GitHub token; the last one can't be removed | Admin |
| PUT | `/api/settings/pin` | Set `{pin}` (any length), or remove it with `""`; signs every device out | Admin |
| PUT | `/api/settings/ai-key` | Save `{key}` in the Keychain, or delete it with `""` | Admin |
| PUT | `/api/settings/usda-key` | Save the USDA FoodData Central key `{key}` in the Keychain (starts lookups), or delete it with `""`. `GET /api/settings` reports `usda_key_set` and `nutrition_status` (the last lookup run's result or error) | Admin |
| POST | `/api/setup/trust-local` | Trust the local CA in this Mac's login keychain (macOS asks for the password) | Admin |

### People

| Method | Path | Purpose | Who |
|---|---|---|---|
| GET | `/api/users` | Everyone's names, for the sign-in page. Signed-in callers also get `created`, `favorites` (in the `?book=` cookbook), `picture` and `former` (earlier credited names); the desktop app also gets each person's devices | anyone |
| POST | `/api/users` | Add a person `{name, full_name}` | Admin |
| PUT | `/api/users/{id}` | Rename `{name, full_name}` | Admin |
| DELETE | `/api/users/{id}` | Remove a person (signs out their devices) | Admin |
| GET | `/api/users/{id}/activity` | Their latest 200 changes, newest first | Admin |
| PUT | `/api/users/{id}/picture` | Set `{picture}`: one emoji, or a JPEG/PNG/WebP `data:` URL up to about 100 KB; `null` removes it | that person, or Admin |
| POST | `/api/favorites` | Change the signed-in person's favorites in the `?book=` cookbook `{add?: [path], remove?: [path]}` (at most 2000); returns the new list. Favorites follow `POST /api/fs/move` | signed in |

See [People](#/settings/help/people).

### Whiteboard and meals

| Method | Path | Purpose | Who |
|---|---|---|---|
| GET | `/api/messages` | The whiteboard notes still showing, newest first | anyone |
| POST | `/api/messages` | Add a note `{text, expires}` (up to 500 characters; `expires` in Unix seconds, or none for until removed) | signed in |
| DELETE | `/api/messages/{id}` | Remove any note | signed in |
| GET | `/api/made` | The log of meals made, every cookbook's: `{at, book, path, title, tags, by?, assumed?}`, oldest first (`book` is `1` for meals from before cookbooks). A network listener doesn't get meals from Mac-only cookbooks | anyone |
| POST | `/api/made` | Log the recipe `{path, assumed}` of the `?book=` cookbook as made now by the caller; returns the whole log. A guess (`assumed: true`, sent by the reader after `ASSUME_AFTER_MIN` minutes on screen) is skipped when the recipe was logged in the last 12 hours; a real entry replaces a guess from the last 12 hours | anyone |
| PUT | `/api/made/{at}?path=&book=` | Confirm a guess: it stops being `assumed` and is credited to the caller, keeping its time | anyone |
| DELETE | `/api/made/{at}?path=&book=` | Remove a guess. Real entries can't be removed (`400`) | anyone |

### The Mac's calendar

Read-only, through EventKit (`calendar.rs`). Off until `settings.calendar.enabled`; `calendars` lists the calendar ids to show; none are shown until one is ticked, and a calendar added later stays hidden. macOS grants access to every calendar at once; the server reads only the listed ones. Each request opens its own event store, so edits in Calendar.app show on the next request (the UI asks when a calendar page is shown or comes back to the front, and every 15 minutes while it stays open).

| Method | Path | Purpose | Who |
|---|---|---|---|
| GET | `/api/calendar?from=&to=` | Events between two Unix times (at most 62 days): `{title, start, end, all_day, calendar, location}`, all-day first, then by start. `[]` when off, when no calendar is ticked or when macOS hasn't allowed access | signed in |
| GET | `/api/calendar/calendars` | `{access: "ok" \| "denied", calendars: [{id, title}]}`. The first call shows macOS's permission prompt and waits for the answer | Admin |

The desktop app needs `NSCalendarsUsageDescription` / `NSCalendarsFullAccessUsageDescription` (`src-tauri/Info.plist`) and the `com.apple.security.personal-information.calendars` entitlement (`src-tauri/Entitlements.plist`), because it's signed with the hardened runtime. A process that isn't an app bundle (the headless `recipes-server`, or `target/debug/recipes-app` during development) is credited to the app that started it, such as Terminal or VS Code. Those have no calendar usage text, so macOS refuses without a prompt and lists that app under Privacy & Security → Calendars. Test the permission in a built `Recipes.app`; `tccutil reset Calendar <bundle id>` clears an entry.
| POST | `/api/feedback` | Append `{kind, text, context}` to `FEEDBACK.md` in the cookbook's folder (`kind`: Bug, Idea or Other; text up to 5000 characters, context up to 2000) | signed in |

### AI

All answer `404` while AI is off and `502` when the provider fails. See [AI assistant](#/settings/help/ai-assistant).

| Method | Path | Purpose | Who |
|---|---|---|---|
| POST | `/api/ai/fix` | Corrected import draft `{markdown, source_text}` → `{markdown}` | Writer |
| POST | `/api/ai/tidy` | Formatting proposal for a recipe `{markdown}` → `{markdown}` | Writer |
| POST | `/api/ai/ask` | Answer `{markdown, question}` → `{answer}` | Writer |

### GitHub

See [GitHub sync](#/settings/help/github-sync).

| Method | Path | Purpose | Who |
|---|---|---|---|
| POST | `/api/git/connect` | Connect the `?book=` cookbook `{url, token}`, run a first sync; returns the sync status | Admin |
| POST | `/api/git/sync` | Sync that cookbook now; returns the status | Admin |
| DELETE | `/api/git` | Stop syncing that cookbook and delete its token | Admin |

### Desktop shell

`POST /api/shell/{action}`, Admin only, and only in `Recipes.app`: the headless server answers `501 not running in the desktop app`.

| Action | Body | Does |
|---|---|---|
| `reveal` | `{path}` in the `?book=` cookbook (`""` = its folder) | Show in Finder |
| `choose-vault` | none | Folder picker (with **New Folder**, so it can make an empty cookbook); returns `{path}`, then `POST` or `PUT /api/cookbooks` |
| `print` | none | Print the window |
| `save-html` | `{html, name?}` | Write the recipe book to `~/Downloads/<name>.html` (the cookbook's name; `Recipes` without one; numbered when taken), show it in Finder; returns `{name}` |
| `save-pdf` | `{name?}` | Print the window to `~/Downloads/<name>.pdf` with no dialog (`src-tauri/src/pdf.rs`), show it in Finder; returns `{name}` once written |
| `open-url` | `{url}` (`http://` or `https://` only) | Open in the default browser |
| `restart` | none | Restart the app |
| `autostart` | `{enabled}` (optional) | Set or read Open at login; returns `{enabled}` |
| `update-check` | none | Returns `{version, notes, ready, mode}` (nulls when up to date). With the `updates` setting at `download` or `install`, it is also downloaded or installed first; `ready` says only a restart is left |
| `update-install` | `{quiet?}` | Install (unless it already is) and restart; returns `{restarting}`. `quiet` only restarts while the window is closed |

### Outside the API

| Method | Path | Purpose | Who |
|---|---|---|---|
| GET | `/ca.crt` | The local CA certificate as `Recipes-CA.crt` (404 before sharing has started) | anyone |
| GET | `/setup` | The device setup page; plain-HTTP listener only | anyone |
| GET | anything else | The embedded UI (`index.html` for unknown paths); unknown `/api/…` paths get `404 no such endpoint` | anyone |

## The activity log

`activity.log` in the data folder: one JSON line per change, appended by the guard after a **successful** write (any method but GET, HEAD and OPTIONS) by a known person, desktop included:

```json
{"t": 1767225600, "user": "<person id>", "name": "Ann", "method": "PUT", "path": "/api/files/Pies/Pumpkin%20Pie.md"}
```

A change in a cookbook other than `1` also records `"book": "<id>"`.

- Not logged: `/api/session`, `/api/shell/…`, `/api/ai/…`, and import steps other than `/api/import/{job}/save`, since they change nothing.
- Moves and import saves record the endpoint, not the recipe's name (that is in the request body).
- The file is created readable by the owner only; past 1 MB it becomes `activity.log.1` (replacing the older one), and a person's list reads both. Settings → People shows each person's latest changes through `GET /api/users/{id}/activity`.
