# Your own MusicBrainz and Discogs

[Why you'd want this](architecture.md#skipping-the-rate-limits): your own copies
have no rate limits, so imports go much faster. This page sets them up.

[lightweight-mb](https://github.com/nrs-org/lightweight-mb) and
[lightweight-discogs](https://github.com/nrs-org/lightweight-discogs) are
separate projects, written in Go. Clone either one. To build it, you need Go
and a C compiler, then run `make build` inside its folder.

## MusicBrainz

You need about 20 GB of disk, and 30 to 40 GB while it works.

**1. Download a dump.** From the
[MusicBrainz downloads](https://musicbrainz.org/doc/MusicBrainz_Database/Download),
get these three files from the same, most recent dump:

- `mbdump.tar.bz2`
- `mbdump-derived.tar.bz2`
- `mbdump-cover-art-archive.tar.bz2`

Use a recent one. Updating later needs every update since the dump to still be
available.

**2. Import it.** Pick a folder for the database. The target file must not
exist yet.

```sh
bin/lightweight-mb import-dump --db /path/to/musicbrainz.db \
  mbdump.tar.bz2 mbdump-derived.tar.bz2 mbdump-cover-art-archive.tar.bz2
```

You don't need to unpack the files first. When it's done, check the result
with `bin/lightweight-mb inspect --db /path/to/musicbrainz.db`.

**3. Run it.**

```sh
bin/lightweight-mb serve --db /path/to/musicbrainz.db --listen 127.0.0.1:5001
```

**4. Tell musiclib.** In `providers.yaml`:

```yaml
musicbrainz:
  base_url: http://127.0.0.1:5001/ws/2
  server_replication:
    url: http://127.0.0.1:5001/healthz
```

**5. Keep it up to date.** It doesn't update itself. See
[Keeping it up to date](usage.md#your-own-musicbrainz-and-discogs-copies).
You need a MetaBrainz token for this, in `METABRAINZ_ACCESS_TOKEN`.

It only copies what musiclib uses, and it only supports the requests musiclib
makes. If MusicBrainz changes its database layout, updating stops until the
copy is rebuilt.

## Discogs

lightweight-discogs reads Discogs' monthly dump straight from the internet
into a database file. The dump is about 11 GB compressed, and it's never saved
to disk. The import needs a lot of temporary space, so point `--tmp-dir` at a
disk with plenty free.

**1. Build it** with `make build compression`.

**2. Import the latest dump.**

```sh
bin/lightweight-discogs sync --storage zstd --db /path/to/discogs.db \
  --tmp-dir /path/to/tmp --reload-url http://127.0.0.1:5002/_reload
```

**3. Run it.** `--upstream` sends anything the dump doesn't have yet, such as
releases newer than the dump, to the real Discogs.

```sh
bin/lightweight-discogs serve --db /path/to/discogs.db \
  --listen 127.0.0.1:5002 --upstream https://api.discogs.com
```

**4. Tell musiclib.** In `providers.yaml`:

```yaml
discogs:
  base_url: http://127.0.0.1:5002
```

**5. Keep it up to date** with the weekly job in
[Keeping it up to date](usage.md#your-own-musicbrainz-and-discogs-copies).

## The URL list

musiclib can also keep a list of every link MusicBrainz knows, so it can skip
asking about links that aren't there ([more](architecture.md#the-url-list)).
Build it once from the same `mbdump.tar.bz2`:

```sh
musiclib-mb_extract_urls /path/to/mbdump.tar.bz2
```

Without a file, it downloads the latest dump itself. It takes a while. The
library update keeps it current from then on.
