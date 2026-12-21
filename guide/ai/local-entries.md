# Your own entries

A **local entry** is an entry that doesn't exist on any website: a song you
wrote, something unreleased, a fan project. You write it as a YAML file.

musiclib treats your folder as one more source, a special one you can write to
without an account, a key or any permission. The files stay on your machine,
so it can be private.

## Setting it up

Point musiclib at a folder in `providers.yaml`:

```yaml
local:
  base_dir: /path/to/local
```

Each folder directly inside it is a **namespace**, a name for one project.
A namespace holds one folder per kind of entry:

```
local/
  demo/
    artists/singer.yaml
    releases/album.yaml
    tracks/song.yaml
```

A track:

```yaml
type: track
aliases:
  - name: Demo Song
    primary: true
children:
  - type: artist
    sources:
      local: ["local://demo/artist/singer"]
```

An album that contains it:

```yaml
type: release
aliases:
  - name: Demo Album
    primary: true
children:
  - type: artist
    sources:
      local: ["local://demo/artist/singer"]
  - type: track
    sources:
      local: ["../tracks/song.yaml"]
    position:
      track_no: 1
```

And the artist is just `type: artist` with a name. A file refers to another
entry by its `local://namespace/kind/name` address, or by a path.

Other things a file can hold: `release_date`, `duration_ms`, and `sources`, to
say where else the entry exists (a Spotify link, say). A child with a
`relation` such as `cover` marks the original it was made from. The
[reference](../../docs/CONFIG_REFERENCE.md#local) has the rest.

## Using it

Once the server is running, it finds new files by itself and re-imports a file
a second after you save it. A file that's broken keeps its last good version
until you fix it.

musiclib also guesses duplicates between entries. If your files already say
what's the same as what, put `soft_match: false` in a `namespace.yaml` in the
namespace folder, and the guessing leaves that namespace alone.
