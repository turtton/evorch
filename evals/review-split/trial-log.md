# C1 Reviewer 追加の試行記録

| PR | C1 flag | Primary R1 must 数 | Added B must 数 | 有効な非重複 must 数 | Added Reviewer 費用 (USD) | メモ |
|---|---|---:|---:|---:|---:|---|
| #0000 (例) | Yes | 2 | 3 | 1 | 0.80 | 架空の記入例（実データではない） |
| #1429 | Yes | 4 | 3 | 0 | 0.89 | 3a-I 境界型、1,881行、F1/F4、head 612c381f。Primary run-01m90r687sz6fgq21xd974x85k、Added B run-01m90s5apc50jk04wfp7vy395h。3件（Plannedの誤帰属、失敗後のContinueでの再発行、dylint）はPrimary must 2/3/4と重複。Added B累計: input 5,043,861 / output 11,711 tokens。 |
| #1427 | Yes | 3 | 3 | 1 | 0.59 | 明示 Include、2,466行（生成物除く 2,137+/329-）、F1(公開IF: SettingsSnapshot.include_notices)/F2(設定ファイル形式)/F3(信頼境界: include 先・verified-local)、head 8aa57d03。Primary run-01m90vsh9me4jm5j0sby71sjvv、Added B run-01m90vshjf4dqexq2y6apjnscc。B の must 3 件のうち、Include 先本文の診断漏れ・run-js overlay の include 非対応の 2 件は Primary must 1/2 と重複、overlay 出力先が元設定と同一実体のとき元 config を破壊する 1 件が非重複。Added B累計: input 2,565,827 / output 11,054 tokens。 |
| #1432 | Yes | 4 | 4 | 2 | 0.82 | project の role profile 選択、2,458行（生成 golden 除く 2,367+/91-）、F1(公開IF: settings.set_project_role_profile)/F2(project config 書き込み)/F3(project 境界)/F4(モデル参照の世代・並行)、head ca267ef6。Primary run-01m90xjj3pa7jzj2frpb4vmywc、Added B run-01m90xjppqrxr2p2hhewn3ywdk。B の must 4 件のうち、復元書き込みの symlink 追従・New profile 候補が Project settings に出ない の 2 件は Primary must 1/3 と重複、project 内検査後のパス再解決（TOCTOU）と復元 E2E が pin・境界を独立に検証しない の 2 件が非重複。Added B累計: input 4,043,707 / output 13,351 tokens。 |
