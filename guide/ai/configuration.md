# Setting it up

musiclib reads a few files from its config folder:

- Linux: `~/.config/musiclib-rs/`
- macOS: `~/Library/Application Support/nrs-org/musiclib-rs/`

Set `MUSICLIB_CONFIG_DIR` to use another folder. To import anything you need
two things: your keys, and `http.yaml`. The rest is optional.

## 1. Keys

Put your keys in a `.env` file in the folder you run musiclib from. Each one
unlocks a source. Skip the ones you don't want.

| Key | Source | Where to get it |
| --- | --- | --- |
| `YOUTUBE_API_KEY` | YouTube | [Google Cloud Console](https://console.cloud.google.com/) |
| `SPOTIFY_CLIENT_ID`, `SPOTIFY_CLIENT_SECRET` | Spotify | [Spotify dashboard](https://developer.spotify.com/dashboard) |
| `DISCOGS_USER_TOKEN` | Discogs | [Discogs settings](https://www.discogs.com/settings/developers) |
| `MUSICBRAINZ_TOKEN` | MusicBrainz | [MusicBrainz applications](https://musicbrainz.org/account/applications) |
| `METABRAINZ_ACCESS_TOKEN` | MusicBrainz updates and dumps | [MetaBrainz](https://metabrainz.org/) |
| `YTDLP_SERVER_URL` | SoundCloud, Niconico | the yt-dlp helper, `http://localhost:3000` |
| `YTMUSICAPI_SERVER_URL` | YouTube Music | the ytmusicapi helper, `http://localhost:9001` |

Discogs refuses requests that come without a token, so you need one to use it.
MusicBrainz works without a token.

## 2. `providers.yaml`

This turns sources on and off and says where to find them. Copy
`config/providers.example.yaml` into the config folder.

To turn a source off, set it to `~`:

```yaml
discogs: ~
```

To use your own copies of MusicBrainz and Discogs
([why](architecture.md#skipping-the-rate-limits)):

```yaml
musicbrainz:
  base_url: http://127.0.0.1:5001/ws/2
  server_replication:
    url: http://127.0.0.1:5001/healthz
discogs:
  base_url: http://127.0.0.1:5002
```

You can also write a key straight into the file instead of using `.env`.

## 3. `http.yaml`

How musiclib talks to the sites: how long it remembers answers, and how fast it
is allowed to ask. Copy `config/http.example.yaml` into the config folder, and
don't skip it. Without it, musiclib asks MusicBrainz too fast and gets
refused with `503` errors. The example already follows each site's rules, so
you can leave it as it is.

## 4. Fetch presets

A preset decides what musiclib grabs when you import an artist or playlist:
the whole discography, with YouTube uploads, only one entry, and so on. Copy the
ones you want from `config/fetch_options/` into a `fetch_options/` folder in
your config folder. They then show up in the player's Import page.

[Following artists](following-artists.md#fetch-presets) explains the choices. To write your own, see
the [reference](../../docs/CONFIG_REFERENCE.md#fetch-options-yaml).

## 5. `match.rhai` (optional)

A script that decides when two entries are the same song. Without one,
musiclib skips that guesswork.

It's yours to write. For each pair of entries musiclib suspects, it calls your
script, and the script answers: merge, relate, defer or distinct. Write your own,
or borrow one:

- `config/match.example.rhai`: a simple one with fixed thresholds. Copy it to
  the config folder and it works as is. Start here.
- [The learned matcher](#the-learned-matcher), which uses a trained model.

The [reference](../../docs/CONFIG_REFERENCE.md#matchrhai--soft-dedup-match-script)
lists what a script receives and what it can call.

### `libinference` (optional)

`libinference.so` is a small add-on library from the
[learned-matcher](https://github.com/nrs-org/learned-matcher) repo. musiclib
works without it. It does two jobs:

- **Faster vector search.** To find songs with similar titles, musiclib
  compares lots of vectors. With `libinference` built with Vulkan support, it
  does that on your GPU. With no library or no GPU it uses the CPU instead, so
  nothing breaks. You don't need to turn anything on: musiclib looks for the
  library in the config folder, then in `~/.local/share/musiclib-rs/inference/lib/`.
  Set `MUSICLIB_INFERENCE_LIB` to use another path, or
  `MUSICLIB_VECTOR_DEVICE=cpu` to force the CPU.
- **The learned matcher**, below.

#### The learned matcher

Instead of fixed thresholds, `match.rhai` can use a trained model to judge
pairs. It comes from the same repo, with the code and scripts to train and run
it.

To use it you need:

- musiclib built with the `ffi` feature (the Nix package already has it)
- `libinference.so` and the scripts, built from the repo and copied into your
  config folder (`match.v20.rhai` is the script to use as your `match.rhai`)
- the model (v20), downloaded from Hugging Face:

```sh
hf download gbnam8/musiclib-learned-matcher --local-dir bundle --exclude README.md
hf download gbnam8/jp-music-title-encoder config.json tokenizer.json \
  model.safetensors model-f16.gguf --local-dir bundle/encoder
```

Point `MUSICLIB_MATCHER_BUNDLE` at the `bundle` folder. The repo's README has
the rest of the steps. Setting `TYPESAFE_API_KEY` adds one more check for the
pairs the model is unsure about.

The model was largely written by Claude and hasn't been carefully audited, as
its Hugging Face page says. Treat it as an experiment.

## In the player

Some things are set in the player, not in files: your update roots
([Following artists](following-artists.md)), Spotify, YouTube and Last.fm
([The player](player.md#settings)).
