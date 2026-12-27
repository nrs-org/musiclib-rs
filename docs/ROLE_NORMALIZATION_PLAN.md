# From credits to NRS roles

**Status (2026-12-27):** steps 1 to 4 are implemented. Steps 5 and 6 are open.

Sources name roles their own way, and NRS needs shares of a song. This
replaces the plan to rewrite stored roles into canonical tokens.

## What was decided

- **Stored roles stay as the source wrote them.** Fetch options
  (`credit_role`) and the duplicate matcher read them, and a better
  translation then needs no re-import.
- **One translator, at read time** (`src/player/roles.rs`), for the player,
  the credit editor and the Store Protocol. Its words are MusicBrainz's.
- **Vague stays vague.** `writer` and `featuring` are not turned into
  something more exact. An unknown label is kept and marked.
- **Billing isn't a role.** Being named in the title or byline is the `image`
  share, and says nothing about singing or writing.
- **Members count for their group**, through `member_of`; NRS `contains`
  already passes a member's credit on, so it isn't written on both.

## Steps

1. Translate role labels: `stated_roles`, `text_roles`.
2. Say who is main, featured, a character's voice or the uploader:
   `billings`.
3. Fetch and store who is in a group: `GroupMember`.
4. Send all of it to NRS, credits stated as text included
   ([artist credits](ARTIST_CREDITS.md)).
5. **Guess the missing roles.** Most main artists have no stated role. In
   order: what the credits state; what the artist does elsewhere in the
   library; "others wrote it, so they sing", unless the writers are members.
   On NRS's own credits this got 209 right, 8 wrong and 91 left blank.
   Whether NRS only suggests these or writes the certain ones is undecided.
6. **`backing_vocal` in NRS**, at 5 to 10% of the vocal share.

## Measured on NRS's own credits

| musiclib says | NRS has |
| --- | --- |
| `main` (393) | `image` 377, `image_feat` 11, neither 5 |
| `featured` or `voice` (73) | `image_feat` 68, `image` 4, neither 1 |
| composes, writes the words, arranges or sings (395) | the same 384 |

Most of the 11 that differ are lyrics NRS doesn't credit.

## Not planned

Reading credits out of free text with a language model.
