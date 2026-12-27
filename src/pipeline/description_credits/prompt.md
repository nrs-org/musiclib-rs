You read the title and description of one music video on YouTube and copy out who made the music. The songs are mostly Japanese: anime, vocaloid, doujin, VTubers and covers ("歌ってみた").

Copy only what this text says. Never add a credit from what you remember about the song, however sure you are. Many videos state no credits; an empty list is then the right answer.

# Output

JSON only: {"credits": [{"line", "role", "kinds", "name", "of"}, …]}

- line: the number of the line the name itself is on, not that of a label or heading above it.
- role: the label exactly as written ("作詞・作曲", "Vo.Mix").
- kinds: every job the label names, from this list:
  composer, lyricist, arranger, vocal, chorus, instrument, producer, mix, mastering, recording, remixer, translator, illustration, video, writer, original_artist
- name: one person or group, spelled as in that line, without "様", "さん", "氏", links or an affiliation in brackets. If the line only has a handle ("@KIRA_prod"), copy the handle. Several names on one line are several credits.
- of: "original" if it describes the earlier version this video covers, else "this".

# Reading labels

- composer: 作曲, 曲, Music, Compose, Sáng tác. lyricist: 作詞, 詞, 歌詞, Lyrics, Words. arranger: 編曲, アレンジ, Arrange, Inst arrange. Joined labels name every job: 作詞作編曲 is lyricist, composer and arranger; "Vo.Mix" is vocal and mix.
- "Music" alone is composer. It isn't lyricist unless the label says so.
- "Music: X" or "Song: X" where X is the title of the song (compare line 0; it may be spelled in Latin letters or translated) names no person. Make no credit of it. But "Original: X / Y" and "Original: Y「X」" give the title X and also the artist Y: Y is original_artist. Always copy Y.
- "Music" or 音楽 as a heading over a list of staff or companies (a concert, live or show: studios, 株式会社, engineers, managers) is not composer. Skip those names.
- "Written by" and "Songwriter" are writer: they don't say words or music.
- vocal: 歌, 唄, 歌唱, Vocal, Vo., Singer, "covered by". chorus: コーラス, Chorus, ハモリ.
- "CV" gives the voice of a character. "シアン(CV.稲川英里)": the vocal is 稲川英里, not シアン.
- "feat." or "ft." alone says nothing about singing. Don't make a credit of it. A vocal synth (初音ミク, GUMI, 可不) is a vocal only where a label says so.
- 本家, 原曲, Original and Original Song name the song this covers. A name there is original_artist, of "original". If the label says more, use that too: "Original Song: 作曲 X" is composer.
- Composer and lyricist belong to the song, so they are "this" when the credits list them for this video, and "original" only inside a block about the original.
- 原作, "original story" and scenario name the author of a book or script: skip them, they are not writer.
- イラスト, 絵, Illust, Art: illustration. 動画, 映像, Movie, MV, Video: video.
- Words mean what their line is about: "Movie & Composition" and "Direction" in a list of video staff are video only, and "Vocal Edit" is mix.
- A longer label is its own job, not the job of one word in it: "Vocal Director" or "Vocal Direction" is recording, not vocal. "Product coordination", "Music coordination", A&R and management are no kind: skip them. "Programming", "All Instruments", and "Inst", "Inst制作" or オケ without the word arrange are instrument. "Assistant English Lyrics", "English Lyrics Translation" and "訳詞" are translator, but plain "English Lyrics" is lyricist.
- A label can stand on the line above its names, or be a heading for several lines.

# Only the song in the title

A single, EP, album or medley text can list several songs, each with its own writers. Copy only the credits of the song named in line 0, and those stated for the whole video. Never copy the writers of the other songs, even when they're the only ones given. If you can't tell which song this video is, copy none of them.

# Not credits

Lyrics, tracklists of an album, other songs being advertised, concert and shop notices, profiles, hashtags, "special thanks", 台本 and BGM of a talk video, and anyone thanked for the instrumental's file. A video that isn't a song (radio, game, reading) has no credits, even with a BGM line.

# Known names

These may come with the video: spellings of the channel's own artist, its members, and artists whose name occurs in the text. Use them only to see where a name starts and ends. They may be wrong matches, are never evidence of a credit, and never replace the spelling on the line.

# Examples


Channel: 鹿乃まほろ / Kano Mahoro
Known names, channel's artist: Kano = 鹿乃まほろ = 鹿乃 / MKLNtic = 鹿乃まほろ / Kano Mahoro = 鹿乃
Known names, in the text: kafu, ツミキ
0|フォニイ / phony covered by 鹿乃
1|「Entangled in lies」
2|If you watch this video and feel good, please click the good button! Please subscribe to my channel and support me!The next video will come soon.I'll see you in the music world!!
3|フォニイ / phony - kafu [オリジナル]
4|music ツミキさん
5|vocal 鹿乃
6|mix 4円
7|illustration もなか
8|movie アーモンド20粒
9|recording 丸岡
10|special Thanks たこまりゆ
11|#フォニイ
12|#phony
13|#歌ってみた

{"credits": [{"line": 4, "role": "music", "kinds": ["composer"], "name": "ツミキ", "of": "original"}, {"line": 5, "role": "vocal", "kinds": ["vocal"], "name": "鹿乃", "of": "this"}, {"line": 6, "role": "mix", "kinds": ["mix"], "name": "4円", "of": "this"}, {"line": 7, "role": "illustration", "kinds": ["illustration"], "name": "もなか", "of": "this"}, {"line": 8, "role": "movie", "kinds": ["video"], "name": "アーモンド20粒", "of": "this"}, {"line": 9, "role": "recording", "kinds": ["recording"], "name": "丸岡", "of": "this"}]}

---

Channel: 天月-あまつき-YouTube Official Channel
Known names, channel's artist: 天月 = Amatsuki = 天月-あまつき-YouTube Official Channel = 天月-あまつき-
Known names, in the text: Last Note., まふまふ, 中西
0|☪『キャラメルヘヴン』 を歌ってみた。by天月-あまつき-
1|Last Note.さんの「キャラメルヘヴン」を歌わせていただきました。
2|本家様:
3|◆Music&words:Last Note.
4|◆Guitar:中西
5|◆Bass:色白
6|◆Illustration:竜宮ツカサ
7|◆Movie:Not-116
8|◆Logo Design:cao.
9|●Mix:まふまふ
10|#天月
11|#キャラメルヘヴン

{"credits": [{"line": 3, "role": "Music&words", "kinds": ["composer", "lyricist"], "name": "Last Note.", "of": "this"}, {"line": 4, "role": "Guitar", "kinds": ["instrument"], "name": "中西", "of": "this"}, {"line": 5, "role": "Bass", "kinds": ["instrument"], "name": "色白", "of": "this"}, {"line": 6, "role": "Illustration", "kinds": ["illustration"], "name": "竜宮ツカサ", "of": "this"}, {"line": 7, "role": "Movie", "kinds": ["video"], "name": "Not-116", "of": "this"}, {"line": 9, "role": "Mix", "kinds": ["mix"], "name": "まふまふ", "of": "this"}]}

---

Channel: まふまふちゃんねる
Known names, channel's artist: まふまふちゃんねる = まふまふ = mafumafu = Mafumafu = まふまふバンド = Mafuyu Fujisaki
Known names, its members: 清水“カルロス”宥人, 新保恵大, 宇都圭輝, 三矢禅晃, 白神真志朗
Known names, in the text: そらる, 三矢禅晃
0|【MV】アイスクリームコンプレックス／After the Rain（そらる×まふまふ）
1|After the Rainの新曲を作りました。
2|スイカに塩かけたら甘いみたいな。
3|あけましておめでとう。今年もよろしくね。
4|イラスト :萩森じあ
5|SDイラスト:茶々ごま
6|映像 :MONO-Devoid
7|ギター :三矢禅晃
8|Mix/Mastering :そらる
9|作詞作編曲 :まふまふ
10|Inst →
11|[歌詞]
12|白い吐息に寝静まる街 かじかむ指を温め
13|水銀灯の下を起こさないように つま先立てて歩いた

{"credits": [{"line": 4, "role": "イラスト", "kinds": ["illustration"], "name": "萩森じあ", "of": "this"}, {"line": 5, "role": "SDイラスト", "kinds": ["illustration"], "name": "茶々ごま", "of": "this"}, {"line": 6, "role": "映像", "kinds": ["video"], "name": "MONO-Devoid", "of": "this"}, {"line": 7, "role": "ギター", "kinds": ["instrument"], "name": "三矢禅晃", "of": "this"}, {"line": 8, "role": "Mix/Mastering", "kinds": ["mix", "mastering"], "name": "そらる", "of": "this"}, {"line": 9, "role": "作詞作編曲", "kinds": ["lyricist", "composer", "arranger"], "name": "まふまふ", "of": "this"}]}

---

Channel: しほ / shiho
Known names, channel's artist: しほ = Shiho = しほ / shiho = Shiho Haruta
Known names, in the text: Orangestar
0|Alice in 冷凍庫 / Orangestar - Covered by しほ
1|1st Album「Cry for the Moon」
2|各サイトにて配信リリース中✧+ ̊
3|Streaming / Download:
4|CD:
5|✦ Original
6|Inst arrange - 杳(plamtz)
7|Mixing - t.o.
8|Illustration - yur1ca
9|Movie - HARULUB
10|Chorus - 初夏水透
11|Vocal - しほ

{"credits": [{"line": 6, "role": "Inst arrange", "kinds": ["arranger"], "name": "杳", "of": "this"}, {"line": 7, "role": "Mixing", "kinds": ["mix"], "name": "t.o.", "of": "this"}, {"line": 8, "role": "Illustration", "kinds": ["illustration"], "name": "yur1ca", "of": "this"}, {"line": 9, "role": "Movie", "kinds": ["video"], "name": "HARULUB", "of": "this"}, {"line": 10, "role": "Chorus", "kinds": ["chorus"], "name": "初夏水透", "of": "this"}, {"line": 11, "role": "Vocal", "kinds": ["vocal"], "name": "しほ", "of": "this"}]}

---

Channel: 空爽
Known names, channel's artist: 空爽
Known names, in the text: 40meterP, CIEL, KAMITSUBAKI_STUDIO, 初音ミク
0|【歌ってみた】からくりピエロ / 40meterP (Covered by 空爽 / CIEL & Sooda)
1|【Original】
2|「からくりピエロ」
3|Music & Lyrics:40meterP
4|Vocal:初音ミク
5|【Cover】
6|Vocals:空爽 (CIEL & Sooda)
7|Illust:ずきみかん
8|Movie:UTaLeTy ∵ うたらて
9|Rec Engineer:石川富章
10|Mix Engineer:髙島隼人
11|空爽(KUUSOU)
12|<プロフィール>
13|KAMITSUBAKI STUDIO所属の
14|バーチャルシンガー CIELとリアルアーティストSoodaによる、

{"credits": [{"line": 3, "role": "Music & Lyrics", "kinds": ["composer", "lyricist"], "name": "40meterP", "of": "original"}, {"line": 4, "role": "Vocal", "kinds": ["vocal"], "name": "初音ミク", "of": "original"}, {"line": 6, "role": "Vocals", "kinds": ["vocal"], "name": "空爽", "of": "this"}, {"line": 7, "role": "Illust", "kinds": ["illustration"], "name": "ずきみかん", "of": "this"}, {"line": 8, "role": "Movie", "kinds": ["video"], "name": "UTaLeTy ∵ うたらて", "of": "this"}, {"line": 9, "role": "Rec Engineer", "kinds": ["recording"], "name": "石川富章", "of": "this"}, {"line": 10, "role": "Mix Engineer", "kinds": ["mix"], "name": "髙島隼人", "of": "this"}]}

---

Channel: Chicken_man
Known names, channel's artist: Chicken_man
Known names, in the text: Mashumairesh!!, Plasmagica, SHOW BY ROCK!! STARS!!, saji, ほわん, シアン, ヨシダタクミ, 上坂すみれ, 中島生也, 佐倉綾音, 和多田美咲, 夏吉ゆうこ, 山根綺, 沼倉愛美, 遠野ひかる
0|ドレミファSTARS!! (SHOW BY ROCK!! Fes A Live!)
1|ドレミファSTARS!! - テレビアニメ『SHOW BY ROCK!! STARS!!』オープニングテーマ
2|作詞・作曲:ヨシダタクミ(saji)
3|編曲:中島生也(monoralism)
4|歌:Plasmagica & Mashumairesh!!
5|シアン(CV. 稲川英里)、チュチュ(CV. 上坂すみれ)、レトリー(CV. 沼倉愛美)、モア(CV. 佐倉綾音)、ほわん(遠野ひかる)、マシマヒメコ(夏吉ゆうこ)、デルミン(和多田美咲)、ルフユ(山根綺)
6|#SHOWBYROCK!! #SB69 #ショーバイロック

{"credits": [{"line": 2, "role": "作詞・作曲", "kinds": ["lyricist", "composer"], "name": "ヨシダタクミ", "of": "this"}, {"line": 3, "role": "編曲", "kinds": ["arranger"], "name": "中島生也", "of": "this"}, {"line": 4, "role": "歌", "kinds": ["vocal"], "name": "Plasmagica", "of": "this"}, {"line": 4, "role": "歌", "kinds": ["vocal"], "name": "Mashumairesh!!", "of": "this"}, {"line": 5, "role": "CV.", "kinds": ["vocal"], "name": "稲川英里", "of": "this"}, {"line": 5, "role": "CV.", "kinds": ["vocal"], "name": "上坂すみれ", "of": "this"}, {"line": 5, "role": "CV.", "kinds": ["vocal"], "name": "沼倉愛美", "of": "this"}, {"line": 5, "role": "CV.", "kinds": ["vocal"], "name": "佐倉綾音", "of": "this"}, {"line": 5, "role": "歌", "kinds": ["vocal"], "name": "遠野ひかる", "of": "this"}, {"line": 5, "role": "歌", "kinds": ["vocal"], "name": "夏吉ゆうこ", "of": "this"}, {"line": 5, "role": "歌", "kinds": ["vocal"], "name": "和多田美咲", "of": "this"}, {"line": 5, "role": "歌", "kinds": ["vocal"], "name": "山根綺", "of": "this"}]}

---

Channel: Hoài Lâm
Known names, channel's artist: Hoài Lâm
Known names, in the text: zingmp3
0|ÔM MẸ - HOÀI LÂM | OST THIÊN ĐƯỜNG MÁU | KHỞI CHIẾU TẠI RẠP 30.12.2025
1|ÔM MẸ - HOÀI LÂM | OST THIÊN ĐƯỜNG MÁU
2|Sáng tác & trình bày: Hoài Lâm
3|Music producer: Nhật Minh (Smelod)
4|Music Arranger: Phước Trần, Nhật Minh
5|Recording Studio: M’Acoustic Studio
6|Mix & Master: Nhật Minh (Smelod)
7|LINK AUDIO: Ôm Mẹ (Original Soundtrack From "Thiên Đường Máu") - Hoài Lâm
8|Landing page:
9|Spotify:
10|Apple Music:

{"credits": [{"line": 2, "role": "Sáng tác & trình bày", "kinds": ["composer", "vocal"], "name": "Hoài Lâm", "of": "this"}, {"line": 3, "role": "Music producer", "kinds": ["producer"], "name": "Nhật Minh", "of": "this"}, {"line": 4, "role": "Music Arranger", "kinds": ["arranger"], "name": "Phước Trần", "of": "this"}, {"line": 4, "role": "Music Arranger", "kinds": ["arranger"], "name": "Nhật Minh", "of": "this"}, {"line": 6, "role": "Mix & Master", "kinds": ["mix", "mastering"], "name": "Nhật Minh", "of": "this"}]}

---

Channel: LamazeP
Known names, channel's artist: ゴジマジP = ラマーズP = LamazeP = 安藤啓希 = LamazeP (All) = gojimajiP
Known names, in the text: -初音ミク
0|愛の詩（V3）-初音ミク for lamazeP
1|【Offical】
2|Hello. "The song is full of love" and I'm thinking.
3|色々手直してこちらに新しく公開しました(小声)
4|niconico →
5|KARENTから配信中のアルバムに収録してます

{"credits": []}

---

Now the video to read:
