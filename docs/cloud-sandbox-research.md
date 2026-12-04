# クラウド sandbox で thread/lane を動かす構想: 調査メモ（議論用）

- 取得日: **2026-12-04**（価格・仕様はすべてこの日時点。変動するので契約前に再確認すること）
- 目的: 「evorch の thread/lane をクラウド sandbox で動かす」構想の方向性をユーザーと議論するための材料。**実装・アカウント作成・費用の発生する操作は一切していない。**
- 表記: 価格は特記なき限り USD、Linux、税・転送・ログ・ディスク別。`未確認` = 材料から確認できなかった（**非対応を意味しない**）、`推測` = 材料からの推論または一般的知識（一次情報未取得）、`仮定` = 試算のために置いた前提。

## 0. 調査の限界（先に読む）

1. **材料**: 本メモは、(a) ハイパースケーラ統合報告、(b) sandbox SaaS／安価 VM／自前 microVM 統合報告、(c) 先行事例統合報告、(d) 現行コードの差し込み点・認証・worktree の explorer 報告（ファイル:行の根拠付き）、(e) 利用実績の集計（自分の SQLite DB コピーを読み取り専用で集計）、(f) 作成時にリポジトリを直接読んで確認したコード上の差し込み点、に基づく。初版では (a)〜(d) の第1ラウンド分が読めず Cloudflare・Northflank・AgentCore・Vercel Sandbox・OpenHands 等を未確認としていたが、**統合版が揃ったので今版で補完した**。
2. **残る未確認**（実測も契約もしていない公開情報の調査である）:
   - **起動時間**: 公式が数値で述べているのは Blaxel の **resume 約 25 ms**（公称値。cold start は未確認）と GKE Agent Sandbox の **warm pool 利用時は通常 1 秒未満**（公式の通常値。warm pool 無しの cold は未確認）だけで、Lambda MicroVMs は snapshot からの起動・再開が *near-instant* という定性的説明のみ。他は未確認。比較表の起動欄では「公称/通常/推測/未確認」と「cold start」「resume」を区別して書いた。ビルド性能（cold/warm、`target/` の I/O）も未測定。
   - 動的料金ページ・一部ドキュメントが 403 等で原文を取得できず、**検索結果越しの値**（CodeBuild、Daytona、Vercel、Northflank、Depot、Hetzner、Nitro Sandboxes の suspend 可否など）が混在する。表では出典の性質を区別した。
   - Azure dynamic sessions custom container の session 上限、ACI のリージョン別 quota、AgentCore Runtime の disk・寿命、Lambda MicroVMs の実スケール上限、Codex Cloud/Claude Code cloud/Devin/Cursor の vCPU/RAM、各製品の未コミット変更転送範囲、Kiro（本文 403）、Augment（該当資料を特定できず）。
   - コード側: Claude Agent SDK 固有の認証受け渡し、実環境で選択される credential store の具体ディレクトリ、個々のファイル系ツールの全境界処理、VM 再現に必要な依存物の完全な一覧。`docs/`・decisions を `remote execution` 等で検索した範囲では既存のリモート実行機能は見つからなかったが、**同義語まで含めた網羅的な不存在は未確認**。
3. 材料間の矛盾・不一致は各所に「矛盾」と注記した（Lambda MicroVMs の上限記述、Nitro Sandboxes の snapshot 可否など）。矛盾する場合は統合報告の新しい記述を優先した。
4. 利用実績は直近 30〜60 日分。コマンドの 29.68% が保持ポリシーで削除済みのため、ビルド時間（シナリオ C）は下限とも上限とも言えない。
5. 第三者の価格一覧（usage.ai、whichvm 等）由来の値と、公式の動的料金ページを検索結果越しに確認した値が混在する。**推測値を公式値として扱っていない。**

---

## 1. 要約

### 1.1 結論（推奨 2〜3 案）

| 順位 | 案 | 概要 | 月額（30 日。計算式は §4） | 推す理由 / 主な懸念 |
|---|---|---|---:|---|
| **1** | **固定費型（条件付き）: 高性能 VM を 1〜2 台常時稼働（Hetzner 等）＋ lane ごとにコンテナ/microVM を自前で切る。まずは SSH 越し** | **現行価格で、約 348 GiB（≈ 374 GB）のビルドプールをそのまま載せられる構成は材料では確認できていない**（CPX42 は 320 GB、CAX31 は 160 GB、DigitalOcean Basic は 320 GiB、Vultr は 350 GB［第三者のみ］。CCX33 の disk は未確認、AX/オークションは現行価格未確認）。前提は **(a) 作業集合だけの縮小プール（fork の GC 併用。目標容量は推測で未実測）、(b) 追加 volume（単価未確認）、(c) 現行価格を確認した専有サーバ** のいずれか。2 台構成はホストごとにプールを持つため、各台の disk に収める必要がある | 約 **$80〜160**（CPX42×1 = €69.49 ≈ $80、CPX42×2 = €138.98 ≈ $160／CCX33×1 = €138.49 ≈ $159。**EUR→USD は 1.15 と仮定**、Hetzner 価格は検索結果ベース）。CAX31×2（≈ $48、160 GB）は縮小プールと Arm 検証が前提の参考値で推奨帯に含めない。旧 AX42 価格（€46.19）は現行見積もりに使えないので含めない | 利用量が増えても月額が動かない。直近 5 日の平均同時 lane は約 4.8〜5.4（ピーク 20〜21）。Cargo 処理は観測できた範囲で活動時間の約 2〜7%（欠損あり。lane 間のビルド重複は未集計）。**懸念（未検証）**: 容量（左記）、収容数・同時ビルド制御（既存 `ShellCpuBudget` は CPU 帯域の集約上限であって、ビルドの直列化・同時数制限ではない。`crates/sandbox/src/cpu_budget.rs:1,49–79`。同時ビルドの排他/キューは別途設計が要る）、運用（障害・再配置・隔離の自前実装）、Arm 互換 |
| **2** | **従量型: Spot VM を lane ごとに起動（Azure F8s v2 / GCE c3 / EC2 c7i の Spot）。永続 EBS/PD にプールを置き snapshot から復元** | 実働中だけ起動（シナリオ A）、停止中はディスクだけ課金 | A: **$68〜180**（compute 小計のみ。保持・復元込みは §4.4.1 で条件次第）、B: **$127〜331**、E（直近 5 日が継続）: $259〜674（最安 Azure Spot でも E は予算超過に近い） | 低利用期は最安クラス。ただし Spot 中断・起動時間（未確認）・プール復元（数百 GB）が運用の肝。中断は lane の「再開可能性」設計（既存の lane 復旧）と相性を要検証 |
| **3** | **SaaS／マネージド（PoC・低頻度用）: lane まるごとなら Sprites / Morph / Blaxel / Daytona など snapshot・pause を持つ SaaS、ビルド切り出しだけなら CodeBuild / Cloud Run Jobs / Fargate** | 実装が最小で済み、体験（pause/resume・fork）が早く試せる | 8 vCPU/16 GB をフルに確保する課金のものは A でも **$250〜690 以上**（予算超過。Northflank で $247〜283、Morph Scale プラン換算で約 $250〜290［推測］、Vercel は $1,227〜）。**実使用量課金の Sprites は条件次第で $172〜192（推測）**、Lambda MicroVMs の baseline+burst は $170〜187（推測）。**ビルドのみ（C、観測 Cargo 時間そのままの参考ケース）なら Fargate $25、Cloud Run Jobs $41、CodeBuild $77**（観測時間は上下どちらとも言えず、CodeBuild は約 2.6 倍で $200。§4.4 の感度表） | 予算に収めるには「小さい VM を既定にしてビルド時だけ増やす」か「ビルドだけを送る」使い方に限る。スペック保証（16 GB 確保、8 vCPU 確保）が未確認のものが多い。ビルド切り出しはプール（cache）復元が課題 |

### 1.2 予算判定（月 $100〜200）

**判定の区分**: 金額は 3 層に分ける。(1) **compute 小計**（§4.4。VM 時/月 × 時間単価のみ）、(2) **保持・復元を含む試算**（§4.4.1。停止中 disk や状態の保持、削除・再作成と復元を含む）、(3) **未確認費用**（通信・NAT・IPv4・snapshot 単価・Hetzner/Azure/GCE の disk/volume 単価・Spot 中断時の再実行）。判定は **収まる**（保持込みの全幅が $200 以下）／**超過**（全幅が $200 超）／**条件次第**（幅が $200 をまたぐ、または削除・復元、Arm、容量、未確認費用に依存）で統一する。**無条件に「収まる」と言える候補はない。**

- **A（実働中のみ起動, 900〜1030 VM 時/月）**: compute 小計が $200 以下 = Hetzner CAX31/CPX42 時間課金、Azure/GCE/EC2 の Spot、DigitalOcean。**ただし判定は条件次第**（例: EC2 c7i Spot は compute $135〜154 だが、自メモの 7 lane × 100 GB EBS 保持を足すと $191〜210 で上限をまたぎ、通信・IP・snapshot はその前。Hetzner 時間課金で「実働分のみ」にするには削除・再作成と状態復元が要る。§4.4.1）。**超過** = Koyeb Standard（$207〜237）、8 vCPU/16 GB 常確保のマネージド・SaaS 全般（Northflank $247〜283、Fargate ARM $284〜、Fargate x86 $356〜、Morph $360〜、E2B/Daytona/Blaxel $600〜、Modal/Depot $850〜、Vercel $1,227〜）、EC2 オンデマンド（$261〜368）、CodeBuild（$1,080〜）。
- **B（高利用期, 1680〜1890 VM 時/月）**: compute 小計が $200 以下 = Hetzner CAX31 時間課金（$64〜73、Arm）、Azure Spot（$127〜143）。いずれも保持・復元・未確認費用を足すと**条件次第**。EC2/GCE Spot は $240〜331 で**超過**。固定費型（CPX42 等）は月額が動かないが、容量・収容数が未検証のため**条件次第**。
- **C（ビルド中のみ, 観測 Cargo 時間そのまま約 64 VM 時/月）**: **参考ケース**。compute 小計は $2〜92 で、観測時間のままなら多くの候補が $200 以下だが、観測時間は**下限でも上限でもない**（command 削除による欠損で過少、承認待ち・待機を含み得る点で過大の両方）。同期・起動・cache 復元の時間は含まれていない。請求時間が観測の何倍で $200 に達するかは §4.4 末尾の感度表。「ビルドだけをクラウドへ出す」案の予算上の余地は大きそうだが、**結論ではなく実測で確認すべき仮説**。
- **D（lane 作成から最大 8 時間起動, 1086〜2007 VM 時/月）**: compute 小計が $200 以下になり得るのは Hetzner 時間課金（CAX31 $42〜77、CPX42 €121〜224 ≈ $139〜258 の下側）と Azure Spot（$82〜152）。停止できる前提でも**条件次第**で、他は**超過**。**停止（suspend/stop）できない従量型はこの使い方を避けること。**
- **lane 存続中ずっと起動（上限なし, 約 5,024 VM 時/月）** は、どの時間課金型でも成立しない（最安の Hetzner CAX31 時間課金でも約 $194、Azure Spot で約 $380、他は更に高額）。
- 利用が直近 5 日の水準（A 相当 約 114〜129 VM 時/日 = 3,420〜3,856 VM 時/月、シナリオ E として追加）で続く場合、compute 小計が $200 以下なのは **Hetzner CAX31 時間課金（$133〜149。実働分のみ課金・Arm・160 GB の前提）** と **固定費型の CPX42×1〜2（$80〜160。容量・収容数は未検証）** だけで、いずれも**条件次第**。Spot は $259〜674 で**超過**。**利用量が伸びる傾向にあることが、固定費型を第 1 候補（条件付き）に置く理由**だが、その収容性は未検証。

### 1.3 最初に決めたいこと（議論の入り口。詳細は §8）

1. 目的は「ビルド/テストの切り出し」か、「lane まるごとの隔離実行」か（コストが 1〜2 桁変わる）。
2. 単位は thread か lane か（推奨: lane。§6.1）。
3. 認証情報は VM に置くか、ローカルの core が持ったまま代理するか（推奨: 代理。§5.4）。

---

## 2. 候補の比較

目安: Rust 大型 workspace をビルドするには 8〜16 vCPU / 16〜32 GB / 50〜100 GB（evorch 自体のビルドプールは約 348 GiB、§5.2）。

凡例: ○ = 目安を満たす構成を確認、△ = 一部不足・構成依存、× = 確認できた上限が目安未満。

### 2.1 AWS

| 候補 | 価格 | 起動の速さ | CPU/メモリ/ディスク上限 | 永続ボリューム・snapshot | ネットワーク制御 | API |
|---|---|---|---|---|---|---|
| **Lambda MicroVMs**（2026-06-22 発表、GA。ARM64、US East/West、Ireland、Tokyo）△ | us-east-1 ARM: CPU $0.0000276944/vCPU 秒、メモリ $0.0000036667/GB 秒。8 vCPU/16 GB = **$1.0089/時**、16/32 = $2.0179/時、1/2 = $0.1261/時（算術）。snapshot 書込 $0.0038/GB、読込 $0.00155/GB、保存 $0.08/GB 月（イメージ最低保持 1 週間）。停止中は compute 課金なし | AWS は snapshot からの起動・再開を *near-instant* と説明（定性的。cold start・resume とも数値は未確認） | 発表ブログ: 最大 16 vCPU/32 GB/**ローカル disk 32 GB**、総 runtime 最大 8 時間（料金ページは「最大 8 時間 suspend」と説明、両者の関係は未確認）。**矛盾**: 料金ページの一般説明は自動スケール上限 4 vCPU/8 GB、別の料金例は 16/32。**確保できるサイズは未確認**。32 GB では `target/` に不足 | suspend でメモリ+ディスクを保存し再開。EFS・S3 Files をマウント可（VPC 無しも可、外部 VPC からは既定無効、IAM・同一リージョン要）。**Cargo の小ファイル/rename/ロックの性能は未検証** | VPC 構成あり/なし両対応。egress 制御の詳細は未確認 | 専用 lifecycle API・CLI |
| **Nitro Sandboxes**（2026-11-09 GA、追加料金なし）△ | sandbox 自体は無料。下層 EC2、EBS、通信、EKS 管理料は別 | 公式の数値保証は未確認 | 親 EC2 の容量を利用（EKS Pod / ECS Task / EC2 上の軽量 VM）。sandbox ごとの上限は未確認 | EBS/EFS/S3 は利用可。**pause/resume・snapshot/restore は非対応**（EC2 ドキュメントの検索結果。原文 403 で再確認要）。EBS の disk snapshot と実行状態（メモリ）snapshot は別物 | VPC CNI、SG/VPC | EKS/ECS/EC2 の API |
| **Fargate（ECS/EKS）** ○ | 公式の料金例単価。x86 Linux 8 vCPU/16 GiB = **$0.395/時**（`3600×(8×0.000011244+16×0.000001235)`）、ephemeral 合計 100 GiB で $0.404、**ARM 8/16 = $0.316/時**。秒課金・Linux 最低 1 分。Fargate Spot は **ECS のみ**（価格は未確認） | 未確認 | 8 vCPU/16 GB、16 vCPU/32 GB の組合せに対応。料金ページには最大 32 vCPU/244 GB の組合せも掲載。最大実行時間は未確認。ephemeral は既定 20 GB（追加可） | ephemeral は終了時に消失。永続化は外部ストレージ（EFS/EBS の具体条件・性能は未確認） | VPC/SG | ECS/EKS API。コンテナ内 Docker は未確認 |
| **EC2 オンデマンド/Spot/Graviton** ○ | 第三者一覧（usage.ai）。8/16 us-east-1 OD / Spot: c7i.2xlarge $0.357 / $0.1497、c7g.2xlarge $0.290 / $0.1749、c8g.2xlarge $0.319 / $0.1851、c7a.2xlarge $0.411 / $0.1661。東京は OD で約 +26%（c7i.2xlarge OD $0.4494 / Spot $0.1783、c7g $0.3638 / $0.1730）。16/32 の OD は 2xlarge の 2 倍＝**推測**（c7i.4xlarge 約 $0.714）、Spot は掲載値（c7i.4xlarge $0.2761、c7g.4xlarge $0.2295、c8g.4xlarge $0.2689）。Spot は時点・ゾーンで変動。gp3 100 GB = $8/月（東京 $9.6）、public IPv4 $3.65/月 | 数十秒〜1 分程度（**推測**。AMI 構築・プール復元は別途） | 事実上任意（8〜16+ vCPU、数百 GB EBS） | EBS（停止中も課金）、EBS snapshot、AMI | SG/NACL/VPC。egress は NAT・プロキシで制御可（**推測**） | EC2 API（成熟）。Graviton は ARM64 互換性要確認 |
| **CodeBuild** ○（バッチ用） | Linux Large(8/16) **$0.02/ビルド分 = $1.20/時**（us-east-1、検索結果。東京未確認、分単位切上げ） | ビルドごとに provision（数値未確認） | Large = 8 vCPU/16 GiB/128 GB。build timeout 最大 36 時間 | 一時環境。成果物・cache は外部化 | VPC 接続可 | CodeBuild API。特権コンテナ条件は未確認。**対話型 lane 全体のホストには不向き（推測）** |
| **AgentCore Code Interpreter** × | 2 vCPU/8 GB 継続で約 $0.255/時（`2×0.0895+8×0.00945`、検索結果の単価） | 未確認 | 2 vCPU/8 GB/10 GB disk、セッション最大 8 時間 | 一時ファイルは終了時に消去 | 未確認 | あり。大型ビルド本体には小さい |
| **AgentCore Runtime** △ | 未確認 | 未確認 | 構成により最大 8 vCPU/32 GB（検索結果）。disk・寿命は未確認 | 未確認 | 未確認 | API あり。Code Interpreter とは別サービス |
| **Lambda Managed Instances** | 未確認 | 未確認 | 要確認（関数向け。MicroVMs の汎用 sandbox lifecycle とは別） | — | — | — |

### 2.2 GCP / Azure

| 候補 | 価格 | 起動 | 上限 | 永続・snapshot | NW 制御 | API |
|---|---|---|---|---|---|---|
| **GCP Cloud Run Jobs**（Tier 1: Tokyo/Iowa）○ | CPU $0.000018/vCPU 秒、メモリ $0.000002/GiB 秒。8/16 = **$0.6336/時**。無料枠 月 240,000 vCPU 秒/450,000 GiB 秒（約 $5 引き）。最低 1 分。Iowa の ephemeral disk $0.000109589/GiB 時（Tokyo 同額かは未確認） | 未確認 | 最大 **8 vCPU/32 GiB**（上限付近）、CPU task 最大 7 日。ephemeral disk 最大 100 GiB（検索結果）、既定の合計 quota 10 GiB | ephemeral は終了時に消失。永続は別設計 | VPC egress（詳細未確認） | Cloud Run Admin API。第 2 世代実行環境（第 1 世代の gVisor と同一とは仮定しない）。nested Docker は未確認 |
| **Agent Sandbox on GKE**（K8s SIG Apps OSS）△ | 下層ノード課金（クラスタ管理料等は未確認） | warm pool 利用時は公式が通常 1 秒未満と説明（通常値。warm pool 無しの cold start は未確認） | Pod・node・PV の設計次第 | suspend は Pod を削除し PV を保持。メモリ保持は Pod snapshot が必要で、**gVisor 必須・microVM 非対応** | template 経由は既定 deny の NetworkPolicy | Kubernetes CRD/SDK。コントローラの導入・更新は利用者責任 |
| **GCE**（第三者一覧 usage.ai、Billing Catalog 由来、2026-12-04 更新）○ | Iowa OD / Spot: c3-standard-8（8/32）$0.4032 / $0.1428、c4-standard-8（8/30）$0.3953 / $0.2366、n2d-standard-8 $0.338 / $0.1879、t2d-standard-8 $0.338 / $0.2028。Tokyo OD / Spot: c3 $0.5178 / $0.1885、c4 $0.5077 / $0.3038、n2d $0.4336 / $0.2594、t2d $0.4336 / **$0.1028（Iowa より極端に安く要確認）** | 数十秒（推測） | 任意 | PD、snapshot | VPC/FW | Compute API |
| **Cloud Workstations** | 未確認 | 未確認 | 構成依存。無人 lane への適性は未確認 | 永続開発環境向け | 未確認 | 未確認 |
| **Azure Container Apps dynamic sessions**（Code Interpreter / custom container）| Dedicated プランの pool 課金。**1 session あたりの $/時は算出不可**（リージョン別 E16 単価未取得）。ready session も容量コスト。E16 は pool 基盤であり session 上限ではない | ready session を事前確保可。数値は未確認 | **custom container の 1 session 最大 CPU/メモリ/disk は未確認**。Timed の idle cooldown は 300〜3,600 秒（総寿命上限とは限らない） | 未確認 | Hyper-V 分離。outbound は既定無効で pool 単位で有効化（検索結果） | あり |
| **Azure Container Apps Sandboxes**（dynamic sessions とは別）△ | 未確認 | 未確認 | 公式概要の検索結果に 2XL = 8 vCPU/16 GiB。disk・寿命は未確認 | 未確認 | 未確認 | 未確認 |
| **Azure Container Instances（ACI）**△ | 未確認（公式料金ページあり） | 未確認 | 公開資料間で最大値の記述が不一致。8 vCPU/16 GB のリージョン別提供・quota は要確認。最大連続時間は未確認 | Azure Files を永続ボリュームに利用可 | VNet | API あり。nested Docker は未確認 |
| **Azure VM / Spot VM**（第三者 WhichVM）○ | F8s v2（8/16）East US OD $0.338 / **Spot $0.0757**、Japan East OD $0.428 / Spot $0.0791。D8s v5（8/32）East US OD $0.384 / Spot $0.0811、Japan East OD $0.496 / Spot $0.0917 | 数十秒（推測） | F8s v2 のローカル SSD は永続ではない | managed disk、snapshot | NSG | ARM/REST API。Spot は eviction・価格変動あり |
| **Microsoft Dev Box** | 未確認（公式料金ページあり） | 未確認 | 人間向け開発デスクトップの性格が強い。Linux の無人 Rust lane への適合性・容量・API は未確認 | 永続環境 | 未確認 | 未確認 |

### 2.3 Firecracker 系 / sandbox SaaS

8 vCPU/16 GB/50 GB 相当を目標にした時間単価。**多くは「8 vCPU が専有で確保される」ことまでは確認できていない**。構成が提供されるか未確認・disk が含まれない・CPU が boost 上限または実使用課金、という注記は各行に残した。

| 候補 | 価格（8/16/50GB 目安） | 起動 | 上限・注意 | 永続・snapshot | NW 制御 | API |
|---|---|---|---|---|---|---|
| **Morph Cloud** | 1 MCU = 1 vCPU・4 GiB・16 GiB disk の組。標準 $0.05/MCU 時。`max(8, ceil(16/4), ceil(50/16)) = 8` MCU → **約 $0.40/時**。Developer $0 月額（MCU 購入）、Team $40/月・1,000 MCU、Scale $250/月・7,500 MCU。snapshot 別課金 | 未確認 | 公開の Developer MorphVM 上限は 64 vCPU・256 GB・1,024 GB（Devbox と MorphVM の制限を混同しない）。最大寿命、メモリ/プロセスの保持範囲、同時 fork の整合性は未確認 | instance の snapshot、snapshot から別 instance を起動、instance/snapshot それぞれに TTL | 未確認 | REST、Python SDK（Rust は HTTP が候補） |
| **Modal Sandboxes** | non-preemptible $0.00003942/物理コア秒、$0.00000667/GiB 秒。公式の「1 物理コア = 2 vCPU 相当」で 4 コア+16 GiB ≈ **$0.952/時**（CPU/RAM のみ。disk・snapshot 別）。Starter $0/月、$30/月 credit、1 TiB/月 egress 込み | 未確認 | sandbox 寿命最大 24 時間。コンテナ disk 既定 512 GiB（worker 容量依存で 50 GiB の保証・永続性ではない）。物理コアと vCPU の実効性能は同一ではない | filesystem snapshot（root の差分、保持 30 日、同一 snapshot から複数 sandbox を作成可、mounted Volume は含まれない）。memory snapshot は実験的（7 日、作成時に元 sandbox が終了し TCP 切断） | 未確認 | Python SDK 等 |
| **Daytona** | **$0.6673/時**（CPU $0.0504/vCPU 時 + RAM $0.0162/GiB 時 + disk $0.000108/GiB 時、最初の 5 GiB 無料を仮定。検索結果、料金ページ 403・暫定）。秒課金 | 未確認 | 上限・最低月額・無料枠は未確認 | VM sandbox の pause（停止中は disk のみ課金）、snapshot（残存中課金） | 未確認 | あり（言語未確認） |
| **Blaxel** | RAM 課金 $0.0000115/GB 秒 → 16 GB で $0.6624/時 + volume $0.12/GB 月 → 約 **$0.6706/時**。PAYG、無料 tier の sandbox 上限 10。**16 GB 構成で 8 vCPU が確保されるかは未確認** | resume 約 **25 ms**（公式記載の公称値。cold start は未確認） | 数秒〜複数日の workload | idle で自動停止、プロセスを含む snapshot（standby $0.20/GB 月） | 送信先 allow-list、専用 egress gateway（料金に含む） | あり（SDK 言語は未確認）。hardware-isolated microVM。**顧客 VPC に bare-metal を置く方式あり**（OSS セルフホストではない） |
| **Namespace Devbox** | Linux M: **boost 最大 8 vCPU/16 GB**、**$0.48/時**（材料の Linux M 掲載値）+ 永続 50 GB（$0.20/使用 GB 月 ÷ 730 時間 ≈ $0.0137/時）で約 **$0.4937/時**。別記載の「Devbox Minute $0.004」の単位・対象構成は確認できず、**$0.004/分とすると $0.24/時で Linux M の $0.48/時と一致しない**（同じ値とは扱わない）。仮に $0.004/分が Linux M に適用されるなら $0.24 + $0.0137 ≈ $0.2537/時（§4.4 に両案）。Devbox Plus $250/月の掲載あり | 未確認 | **8 vCPU は boost 最大値で専有保証ではない**。full VM | 永続データは使用量課金。停止後の状態・寿命・snapshot/fork は未確認 | egress filtering あり | SDK/CLI（Rust SDK 未確認） |
| **Fly Machines** | performance-8x/16 GB = **$0.3667/時**（検索結果）。volume $0.15/GB 月（50 GB = $7.5/月）、snapshot $0.08/GB 月 | 未確認（stopped→start は高速とされるが数値は未確認） | リージョン差・volume 最低課金・egress・IPv4 は未確認。1 台常時稼働は約 $275/月 | volume あり、snapshot あり。最大継続時間・pause/fork は未確認 | 未確認 | Machines API |
| **Fly Sprites**（公式製品ページを確認） | CPU 実使用 $0.0385/CPU 時、RAM 実使用 $0.021875/GB 時、hot storage $0.000683/GB 時、cold $0.000027/GB 時。**使用量課金**（確保量ではない）。8 CPU+16 GB+50 GB hot の常時使用で **$0.692/時**（CPU/RAM のみなら $0.658） | 未確認 | 100 GB filesystem。**16 GB RAM の保証、最大寿命は未確認**。hardware-isolated VM。公式は bandwidth を現時点で非計測と記載 | 永続 filesystem、checkpoint、sleep/wake。**checkpoint が process/RAM をどう扱うかは未確認** | egress policy あり | HTTP API、TS/Go/Elixir/Python の例 |
| **E2B** | CPU $0.000014/vCPU 秒、RAM $0.0000045/GiB 秒 → 8/16 は算術上 **$0.6624/時**。Hobby 無料、**Pro $150/月 + 使用料** | 未確認 | **算術例であり 8 vCPU/16 GiB/50 GiB の提供確認ではない**。Hobby は最大 8 vCPU/8 GiB・disk 10 GiB・セッション 1 時間。Pro は掲載 disk 20 GiB、CPU/RAM はカスタム、セッション 24 時間。Enterprise は複数日・永続セッション・BYOC の掲載 | 未確認 | 未確認 | SDK |
| **Vercel Sandbox** | 8 vCPU/16 GB で CPU 全使用時 **約 $1.3632/時**（`8×$0.128+16×$0.0212`。CPU は active 時のみ、RAM は割当量。disk 含まず。検索結果・暫定）。Pro/Enterprise 構成 | 未確認 | 連続セッション最大 24 時間（Pro/Enterprise）。サイズ上限は未確認（Conductor 経由では **4 vCPU/8 GB/32 GB エフェメラル NVMe、Amazon Linux 2023、us-east-1**） | エフェメラル。snapshot・永続 storage は未確認 | 未確認 | あり |
| **Cloudflare Containers / Sandbox SDK** × | Workers Paid $5/月。超過 CPU $0.000020/vCPU 秒、RAM $0.0000025/GiB 秒、disk $0.00000007/GB 秒（公式検索結果）。仮に 8/16/50 が使えるなら算術 $0.733/時（CPU 全使用、**提供不可**のため試算対象外） | 未確認 | 確認できた標準最大は **4 vCPU/12 GiB/20 GB**で標準構成では目標未達。上位構成の可否は未確認 | 未確認 | 未確認 | SDK。Rust/HTTP は未確認 |
| **Northflank** | CPU $0.01667/vCPU 時、RAM $0.00833/GB 時、永続 disk $0.11657/GiB 月 → **約 $0.2746/時**（検索結果の暫定値。適用条件未検証）。最大 $20/月の無料資源 | 未確認 | 未確認 | volume と pause を提供（検索結果。pause 中の課金・fork は未検証） | 未確認 | API/CLI、BYOC、microVM sandboxing の記載。SDK 言語未確認 |
| **Depot Sandboxes** | 8 vCPU $0.0004/秒 = **$1.44/時** + Developer $20/月（2 vCPU 換算 2,000 分込み）（検索結果・暫定、docs 403） | 未確認 | RAM・disk 未確認 | 未確認 | 未確認 | 未確認 |
| **Koyeb** | Eco 2xlarge（8/16/20 GB）$0.1152/時（**50 GB に不足**）。Standard 2xlarge（16 vCPU/16 GB/160 GB）**$0.2304/時** | 未確認 | instance は microVM 上のコンテナ。Standard の 160 GB local disk は永続 volume ではない。Eco は永続 volume 不可 | 再配置後の成果物保持に注意 | 未確認 | あり。対話型 agent 適合性は未検証 |
| **CodeSandbox SDK** | 第三者資料で Small(8/16) 約 $0.594〜0.60/時（現行公式で未検証） | 未確認 | 50 GB の容量・料金未確認 | hibernation・fork（報告ベース） | 未確認 | SDK |
| **Runloop**（**候補から除外**） | 公式 CPU $0.108/CPU 時、RAM $0.0252/GB 時、disk $0.00034236/GB 時 → 約 $1.2843/時。Basic $0、Pro $250/月 + 使用料 | — | **第三者がサービス縮小・終了を報告、公式の現行提供状況は未確認** | snapshot branching、Pro で suspend/resume（公式ページ）。停止中も storage 課金 | devbox 単位の egress policy | microVM、Python/TS SDK、REST。Enterprise VPC |

### 2.4 安価 VM / 専有サーバ / 自前 microVM

| 候補 | 価格 | 起動 | 上限 | 永続・snapshot | NW 制御 | API |
|---|---|---|---|---|---|---|
| **Hetzner CPX42**（共有 AMD 8/16/320 GB、ドイツ） | **€0.1114/時、月上限 €69.49**（検索結果、公式原文未取得）。税・IPv4 別 | 未確認 | 8/16/320 GB | **停止しても存在する限り課金**（一般則、要確認）。snapshot あり | FW あり（詳細未確認） | Hetzner Cloud API |
| **Hetzner CAX31**（共有 **Arm** 8/16/160 GB） | **€0.0336/時、月上限 €20.99**（検索結果ベース、公式原文未取得） | 未確認 | Arm: Rust 依存・ネイティブライブラリ・CEF/ブラウザ・コンテナ image の対応確認が必須 | 同上 | 同上 | 同上 |
| **Hetzner CCX33**（専用 8/32） | **€0.2219/時、月上限 €138.49**（検索結果ベース、公式原文未取得） | 未確認 | 専用 vCPU。16 GB でなく 32 GB。disk・転送は再確認 | 同上 | 同上 | 同上 |
| **Hetzner AX/オークション**（専有サーバ） | AX42（8 コア 16 スレッド/64 GB/2×512 GB NVMe）が**旧販促資料で €46.19/月 + 初期 €39。旧価格につき見積りに使えない**。オークションは個体ごと（在庫・設置費・納期が異なる） | プロビジョニングは時間〜日（推測） | 64 GB RAM/1 TB NVMe クラス | ローカル NVMe（障害に注意） | 自前（FW） | robot API（未確認） |
| **DigitalOcean Basic** | 共有 8/16/320 GiB **$0.14286/時、$96/月**、転送 6,000 GiB 込み | 未確認 | CPU 共有 | snapshot（細則未確認） | 未確認 | あり |
| **Vultr** | HP 8/16/350 GB NVMe $96/月（**第三者のみ、公式未確認**） | 未確認 | — | — | — | — |
| **OVHcloud US** | c3-16(8/16) **$0.2154/時**（約 $157/月）。2026-10 以降 Gen3 の local storage・IPv4 は別料金 | 未確認 | 50 GB を含む総額ではない | — | — | — |
| **さくらのクラウド** | 8 仮想コア/16 GB 18,480 円/月、+SSD 100 GB で 22,330 円/月（税込）。**価格表抽出が崩れており要再確認** | 未確認 | — | disk は停止中も課金 | — | あり |
| **ConoHa VPS** | 旧 8 コア/16 GB/SSD 100 GB: 26.7 円/時、上限 15,730 円/月。現行は 8 コアが 24 GB に増量の報告あり。**旧構成・旧価格と断定不可** | 未確認 | — | — | — | — |
| **自前 microVM（専有サーバ上）** | サーバ代のみ（上記）。構成例: 専有サーバ → Linux/KVM → VMM → lane ごとの guest → agent・git worktree | microVM は高速だが数値は自前測定が必要 | ホスト次第。**AX の 8 物理コア/16 スレッドを「8 vCPU lane 2 本を専有」とは単純に見なせない**（RAM・disk IOPS・CPU 競合の実測が要る） | 自前（lane ごとの volume/snapshot） | 自前（egress firewall は回避防止まで自前実装） | 自前。API・image・監視・障害復旧も運用対象 |
| └ **Firecracker** | OSS | — | KVM 必須。VMM 単体で sandbox サービスではない | — | — | — |
| └ **Kata Containers** | OSS | — | OCI/containerd/K8s 連携、複数 hypervisor。**新規採用の第一候補** | — | — | — |
| └ **Cloud Hypervisor** | OSS | — | 低レベル VMM。管理 plane・課金なし | — | — | — |
| └ **Flintlock** | OSS | — | microVM 管理 host service。**保守状況は未確認** | — | — | — |
| └ **firecracker-containerd** | OSS | — | **2026-11-10 に保守終了・archive（新規採用の中心にしない）** | — | — | — |
| └ **microsandbox** | OSS | — | **存在確認のみ。正規 repository・保守状況を十分検証できず推薦保留** | — | — | — |

### 2.5 サービス終了・不確実性（明記）

| 対象 | 状況 |
|---|---|
| **Jules（Google）** | 2026-11-11 以降 read-only、**2026-12-31 サービス終了**。過去の設計事例としてのみ扱う（GitHub 上の branch/PR は残る） |
| **Ona Cloud** | **2026-10-31 終了**。Codex Cloud への環境の自動移行なし。終了案内は commit/push を推奨。旧 customer-cloud 提供の現状は未確認 |
| **Terragon（旧 hosted）** | 終了、終了時点の OSS snapshot が公開（as-is、保守保証なし）。終了日は一次資料で特定できず。同名義の現行サイトは別製品 bb（local-first・self-hostable）で同一視しない |
| **Runloop** | 公式料金ページは残るが第三者がサービス縮小・終了を報告（**不確実**）。**継続確認まで候補から除外** |
| **firecracker-containerd** | **2026-11-10 保守終了・archive** |
| **Conductor** | クラウドは Vercel Sandbox のみ。**自前 cloud machine は未対応**（self-hosted は検討中と記載） |

---

## 3. 先行事例のまとめ

「未確認」は非対応を意味しない。価格・提供状況は変動するため導入前に公式資料と契約画面で再確認すること。

### 3.1 ホスト型エージェントサービス

| 製品 | 環境の作り方 | ローカル同期 | 結果の戻し方 | secret・ネットワーク | 料金 |
|---|---|---|---|---|---|
| **Codex Cloud** | 現行は準備済み cloud environment。task ごとに分離 workspace、既定で最後の turn 開始/resume から最大 **7 日間 VM state を復元可能**（会話履歴の保持とは別）。**Legacy 版**は branch/commit を container に checkout、`universal` image、setup script・任意の maintenance script、container state を最大 12 時間キャッシュ（script・env・secret 変更で無効化）。※Legacy の記述を現行に一般化しない | repo の branch/commit を選択。未コミット転送は未確認 | 回答と diff、PR 作成、追加指示。CLI の `apply` は公式 GitHub issue に言及があるが現行互換性は未検証 | Legacy: setup は ネット可、agent phase は既定オフ（制限付き/無制限に変更可）。secret は setup 時のみ提供し agent phase 前に除去 | ChatGPT の対象プランの枠・追加 credits。Plus $20/月、Pro は複数 tier。API key は別課金。標準 vCPU/RAM は未確認 |
| **Claude Code cloud（on the web）** | Anthropic 管理 VM、または self-hosted（隔離・egress は利用者責任）。setup script はおおむね 5 分以内の完了でキャッシュ。inactivity で VM 回収後は会話履歴のみ復元（停止したコマンドは自動継続しない） | 通常は remote branch。**未 push commit・未コミット変更は含まれない**。`--cloud` で開始、`--teleport` で cloud session をローカルに引き継ぎ。`CCR_FORCE_BUNDLE=1` で非 GitHub repo をローカル bundle として送る経路（元 remote への push 不可。内部形式は未確認） | PR、teleport。session 一覧・archive・PR auto-fix | **git 資格情報・署名鍵と network secrets を sandbox 外に保持**し proxy が代理。ネットは既定で制限（無効化も可、ただし Anthropic API 通信は残る） | Pro $20、Max $100、Ultra $200/月。Claude の利用枠を共有し、並列実行は枠を早く消費。管理 VM の vCPU/RAM は未確認 |
| **Devin** | Linux VM。宣言的 YAML **blueprint** から snapshot を作り、各 session はそのコピーから起動（session 中の変更は snapshot に書き戻さない）。Devin が設定を提案し suggestion card をユーザーが承認する方式もある | GitHub/GitLab/Bitbucket/Azure DevOps 等の SCM 接続。未コミット転送は未確認 | branch/PR 等。ローカル直接取り込みは未確認 | secret は暗号化保存し build と session に**環境変数として注入**（agent に値を渡さない方式とは異なる）。ネット制御は未確認 | Free、Pro $20（日次・週次 quota）、Max $200（週次 quota）、Teams $80（共有 prepaid credits）、Enterprise は ACU 契約。標準 VM は未確認 |
| **GitHub Copilot cloud agent** | cloud sandbox / Actions / custom environment。Actions では `copilot-setup-steps.yml` の job を agent 開始前に実行（**cloud sandbox には適用されない**）。standard/larger/self-hosted runner。setup 失敗時は残りを飛ばしてその時点の環境で agent を開始 | GitHub 中心。未コミット転送は未確認 | PR、session logs | 通常の Actions secrets とは別の **Agents secrets/variables**。組み込み firewall は self-hosted と非互換で、無効化して自前でネット制御 | 個人は **AI Credits**（1 credit = $0.01。Pro $10 で 1,500、Pro+ $39 で 7,000、Max $100 で 20,000）。legacy premium-request が残る契約あり。Actions compute は別。スペックは runner 次第 |
| **Cursor Cloud Agents** | `.cursor/environment.json`。環境を事前 **build** し filesystem snapshot、warm な環境から fork して起動短縮。新 build が失敗なら直近の成功 build を継続利用。install（事前準備）と start（session 開始時）を分離。dashboard で build 状態・ログ・commit SHA を確認 | Git ベース。未コミット転送は未確認 | agent の変更・run を確認。ローカル取り込みの詳細は未確認 | build 用に team/environment secrets、agent 開始時に user secrets を別タイミングで注入 | Premium $30/月以上が対象。第三者モデルは別条件。managed VM は未確認。self-hosted machines の提供あり |
| **OpenHands** | OSS（ローカル Docker sandbox。workspace を mount でき、agent が mount 先を変更し得る）、hosted Cloud、Enterprise（self-host/private cloud）、remote runtime API（別料金体系） | ローカルでは workspace mount。Cloud との同期は未確認 | 未確認 | ネット制御は未確認 | 現行額・スペックは未確認 |
| **Jules**（**終了予定**） | 過去仕様: task ごとの短命 Ubuntu VM、Rust 等を事前導入、setup script を **Run and Snapshot** で検証し成功環境の snapshot を後続 task に利用 | GitHub 経由 clone | branch/PR、途中の publish、diff viewer、pause/resume、コピー/ダウンロード、CLI `jules remote pull --session <id>` | 細かい制御は未確認 | 過去に Free/Google AI Pro/Ultra の枠。ディスク 20 GB（過去の changelog。現行スペックではない） |

### 3.2 ローカルとクラウドの橋渡し・自社基盤・部品（evorch への示唆が大きい）

| 製品 | 環境の作り方 | ローカル同期 | 結果の戻し方 | 料金・自前基盤 |
|---|---|---|---|---|
| **Amp Orbs** | task/thread ごとの orb、snapshot、休止・再開 | **`amp sync`**: 未 push commit を orb から直接取得、orb 側の未コミット変更もコピー。追従モードはローカル clean が必須（終了で元の状態に戻すので追従中のローカル編集は避ける）。`--apply` は 1 回だけ持ち帰る。linked worktree で同一 branch が使えない場合は detached checkout。multi-repo は主 repo のみ | ローカル checkout への反映 | **Self-hosted Orbs**（`spawn/pause/delete`、任意で snapshot）。**agent loop と推論は Amp 側**＝checkout・ディスクが自社でも読んだファイル・コマンド出力・diff は外に出る |
| **Coder** | Terraform template で workspace、devcontainer 対応 | Coder Desktop は VPN tunnel・port forwarding・**双方向ファイル同期**、`coder ssh`/IDE 接続 | workspace 内で git | 自社インフラに展開可。workspace 接続用 agent と AI 機能 Coder Agents は別概念（agent loop は control plane 側）。同期の conflict・worktree 固有挙動は未確認 |
| **DevPod** | devcontainer、provider ごとの VM/container（AWS、SSH 等）。同じ repo に複数 workspace | Git URL または**ローカルフォルダを remote に同期して開始**（開始時のみ確認。継続双方向・ignored の扱いは未確認）、Git 資格情報転送 | SSH/IDE で remote 上の git | OSS |
| **Warp Cloud Agents** | image・repo・setup を environment に定義。hosted または自社基盤（managed worker / unmanaged execution） | local/cloud **handoff**（未コミットを含むか、差分転送の仕組みは未確認） | branch、PR、report、transcript。Warp/web/CLI/API で run を確認 | 自社基盤の料金は未確認 |
| **Sculptor**（Imbue） | desktop + worktree。remote/container backend は**実験的**（UI が起動したコマンドの stdout から接続 URL を得る。SSH remote や cloud VM への応用が説明されるが、backend interface は不安定と明記） | ローカル worktree/branch | merge または PR | OSS。remote の同期・provisioning は未確認（custom backend は完成済みの provisioning/同期機構とは限らず、interface は不安定と明記） |
| **container-use**（Dagger） | 環境ごとに **branch → worktree → Dagger container**。自動 commit、container 状態・操作ログを **Git notes** に記録 | ローカル bare repo/worktree（`container-use` remote は GitHub とは限らない） | `cu merge`（履歴保持）、`cu apply`（自分の commit にできる） | OSS。任意クラウドへの自動オフロードは未確認 |
| **Conductor** | ローカルは macOS worktree、cloud は Vercel Sandbox（4 vCPU/8 GB/32 GB エフェメラル NVMe、Amazon Linux 2023、us-east-1） | 未コミット転送は未確認 | 未確認 | cloud は Pro/Teams/Enterprise、追加 compute 料金なし（将来従量予定）。**自前 cloud machine は未対応** |
| **Terragon OSS** | agent ごとに sandbox + repo copy | `terry` CLI による local takeover | branch/checkpoint/PR | as-is の OSS snapshot（旧 hosted は終了） |
| **Mutagen**（agent ではなく同期部品） | — | SSH 経由の双方向同期。既定 `two-way-safe` は未同期データを失わず解決できない変更を conflict として記録。ignore・VCS 除外を設定可 | — | OSS。採用時は「同じ worktree を双方向同期」か「入力 snapshot と結果取り込みを分離」かが論点 |
| **Factory Droid / Charlie / Kiro / VibeKit / Augment** | Factory: local/cloud agent。Charlie（Charlie Labs）: isolated Linux devbox と親子 task の並列。Kiro: Git repo を remote sandbox に clone（本文 403 で検証不足）。VibeKit: ローカル Docker/各 sandbox provider の SDK。Augment: **該当資料を特定できず未確認** | いずれも未コミット同期の詳細は未確認 | GitHub 経由（commit/branch/PR）が中心 | Factory: Free は BYO inference、有料は managed + rolling rate limits。その他未確認 |

**設計上の学び**

1. **Git を成果物・履歴プロトコルにする**（container-use、Terragon）: 戻し方が branch/commit なら競合管理が Git に寄る。ただし会話・実行状態・ログは Git commit では表せない（コード、未コミット差分、会話・tool 結果、artifact、環境 build ID、sandbox の生存状態を別レイヤーで保持する）。
2. **「一時ミラー」と「一回適用」を分ける**（Amp）: 追従はローカルが clean の間だけ、一回適用は取り込み先を明示。適用前に base commit・差分・conflict 候補を表示し既存作業を黙って上書きしない。
3. **環境 build を lane 実行から分離する**（Cursor/Devin/Jules）: 環境定義 → build → 成功済み snapshot → lane run を独立した履歴にし、各 lane に build ID・元 commit・setup ログを紐付ける。失敗時の挙動（直近の成功 build／起動停止／不完全な環境で続行）は暗黙にせずポリシーとして表示する。
4. **setup と agent の権限を分ける**（Codex Legacy・Claude）: setup 時だけ registry/secret を許可し、agent 実行時は原則制限。可能なら secret 値を sandbox に渡さず proxy 側で付与（Claude 型）。snapshot に secret が残らないか確認。「ネット無効」でもモデル API 通信は残る例外を表示。
5. **provider 契約は `spawn / pause / resume / delete` が最小、snapshot は任意能力**（Amp Self-hosted）。「self-hosted」でも checkout の場所、agent loop の場所、推論先、会話・ログの保存先、secret の保持先は別々に表示する。
6. 「接続（remote control）」「移動（offload）」「handoff（会話・コード・プロセスのうち何を引き継ぐか）」は別操作として UI で分ける。

---

## 4. コスト試算

### 4.1 利用実績（入力）

集計期間: 直近 30 完了日（2026-11-04〜12-03 JST、14 日は 11-20〜）。**1 lane = 1 VM** を割り当てる前提。

| 項目 | 値 |
|---|---|
| lane 作成数（60 日） | 活動 23 日、**活動日平均 9.39 件/日、中央値 6、最大 30（12-02）**、60 日平均 3.6 件/日、直近は 26〜30 件/日 |
| lane 存続時間（216 lane） | 平均 23.63 h、中央値 5.77 h、p90 26.49 h、最大 455.09 h（`last_activity − created`。close 時刻ではない） |
| 同時 lane 数（時間加重、43,200 分） | 平均 **1.25（基本）〜 1.43（空白 5 分補間）**、ピーク **20〜21（12-02）** |
| 直近 5 日（11-29〜12-03）の日別同時平均 | 基本値 5.26/5.00/4.08/5.54/3.86（平均 **4.75**）、補間値 5.74/5.57/4.54/6.47/4.47（平均 **5.36**） |
| Cargo 系処理（識別できた分） | 30 日 193.50 shell 時（呼び出し 2,760 件）。全 shell 計時の 4.51%、イベント実働の 5.33〜6.53%。**30 日の shell 起動の 29.68% は command が保持ポリシーで削除済み** |

### 4.2 シナリオ（VM 時/日 → VM 時/月 = ×30）

| シナリオ | 内容 | VM 時/日（30 日 / 14 日） | **VM 時/月（30 日換算）** |
|---|---|---|---:|
| **A** | 実働中のみ起動 | 29.95〜34.22 | **900〜1030**（898.5〜1026.6 を丸め） |
| **B** | 高利用期（直近 14 日平均） | 55.99〜62.99 | **1680〜1890** |
| **C** | ビルド（Cargo）中のみ起動 | 2.13 | **約 64**（欠損ありで**下限でも上限でもない**） |
| **D** | lane 作成から最大 8 時間起動 | 36.20（30 日）〜 66.90（14 日） | **1086〜2007** |
| **E**（追加） | 直近 5 日の水準が続く場合（基本/補間） | 113.99〜128.55 | **3420〜3856**（= 5 日合計 ÷5 ×30。日別値 126.18+120.00+97.97+133.07+92.72=569.94 など） |
| 参考 | lane 作成から最終活動まで（上限なし） | 167.45（14 日 224.99） | 約 5,024（時間課金型では成立しない） |

### 4.3 計算式・前提

- 月額 = **VM 時/月 × 時間単価**（8 vCPU/16 GB 相当を各 lane に確保する**仮定**。実際の lane はビルド時以外ほぼアイドルなので、サイズを小さくできる候補では下がる）。
- 時間単価は §2 の値。秒課金・最低課金（Cloud Run 最低 1 分、CodeBuild 分切上げ、Hetzner 時間課金）の丸めは**含めない**。
- ディスク・snapshot・転送・IP・無料枠・基本料金は別（§4.5）。表の時間単価が disk を含む候補（Daytona・Blaxel・Namespace・Northflank・Sprites・Fly volume 按分など）は §2 の注記どおり。
- 為替は **1 EUR = 1.15 USD（仮定）**。

### 4.4 候補ごとの月額（**compute 小計のみ**、USD）

この表は§1.2 の (1) compute 小計。判定列は「compute だけで $200 以下か」を示すだけで、**保持・復元を含む総額の判定は§4.4.1**。

| 候補（時間単価） | A | B | C | D | E | compute 小計の判定 |
|---|---:|---:|---:|---:|---:|---|
| **Hetzner CAX31 時間課金**（€0.0336→$0.0386） | 35–40 | 64–73 | 2 | 42–77 | 133–149 | 全シナリオで $200 以下（**実働分のみ課金には削除・再作成と状態復元が要る**、Arm 要検証、160 GB。§4.4.1） |
| **Azure F8s v2 Spot**（$0.0757） | 68–78 | 127–143 | 5 | 82–152 | 259–292 | A/B/D は $200 以下。E は約 $260〜290 で超過 |
| **Hetzner CPX42 時間課金**（€0.1114） | €100–115（≈ $115–132） | €187–211（≈ $215–243） | €7 | €121–224 | €381–430 | A のみ $200 以下。B 以降は固定費型の方が安い（実働分のみ課金には削除・再作成が要る） |
| **GCE c3-standard-8 Spot** Iowa（$0.1428） | 129–147 | 240–270 | 9 | 155–287 | 488–551 | A のみ $200 以下 |
| DigitalOcean Basic（$0.14286、CPU 共有） | 129–147 | 240–270 | 9 | 155–287 | 489–551 | A のみ。月上限 $96/台 |
| **EC2 c7i.2xlarge Spot**（$0.1497） | 135–154 | 251–283 | 10 | 163–300 | 512–577 | A のみ $200 以下（EBS 保持を足すと超える。§4.4.1） |
| EC2 c7g.2xlarge Spot（$0.1749） | 157–180 | 294–331 | 11 | 190–351 | 598–674 | A のみ $200 以下 |
| OVHcloud c3-16（$0.2154、storage 別） | 194–222 | 362–407 | 14 | 234–432 | 737–831 | 境界〜超過 |
| Hetzner CCX33 時間課金（€0.2219） | €200–229 | €373–419 | €14 | €241–445 | €759–856 | A も境界超過 |
| Koyeb Standard 2xlarge（$0.2304、16 vCPU/16 GB/160 GB） | 207–237 | 387–435 | 15 | 250–462 | 788–888 | A 下限でも $207 で超過（適合性も未検証） |
| **Northflank**（約 $0.2746、暫定価格） | 247–283 | 461–519 | 18 | 298–551 | 939–1,059 | A も超過（BYOC・無料資源 $20/月は未反映） |
| EC2 c7g.2xlarge OD（$0.29） | 261–299 | 487–548 | 19 | 315–582 | 992–1,118 | 超過 |
| **Fargate ARM 8/16**（公式 $0.316） | 284–325 | 531–597 | 20 | 343–634 | 1,081–1,218 | 超過（ビルドのみ C なら $20） |
| Azure F8s v2 OD（$0.338） | 304–348 | 568–639 | 22 | 367–678 | 1,156–1,303 | 超過 |
| EC2 c7i.2xlarge OD（$0.357） | 321–368 | 600–675 | 23 | 388–716 | 1,221–1,377 | 超過 |
| Fly performance-8x（$0.3667） | 330–378 | 616–693 | 23 | 398–736 | 1,254–1,414 | 超過 |
| **Fargate x86 8/16**（公式 $0.395） | 356–407 | 664–747 | 25 | 429–793 | 1,351–1,523 | 超過（C なら $25） |
| Morph（約 $0.40、標準単価。Scale $250/月・7,500 MCU 込みなら A で約 $250〜290［推測］） | 360–412 | 672–756 | 26 | 434–803 | 1,368–1,542 | 超過（スペック保証なし） |
| GCE c3-standard-8 OD Iowa（$0.4032） | 363–415 | 677–762 | 26 | 438–809 | 1,379–1,555 | 超過 |
| Namespace Devbox（**$0.4937**、Linux M 掲載 $0.48/時 + 永続 50 GB、boost 8） | 444–509 | 829–933 | 32 | 536–991 | 1,688–1,904 | 超過 |
| └ Namespace 仮定案（$0.004/分 = $0.24/時 を Linux M に適用した場合、**$0.2537**、確認できない仮定） | 228–261 | 426–479 | 16 | 275–509 | 868–978 | 仮定案でも超過（結論は変わらない） |
| Lambda MicroVMs 4/8（$0.5045） | 454–520 | 848–954 | 32 | 548–1,013 | 1,725–1,945 | 超過 |
| CodeSandbox（約 $0.60） | 540–618 | 1,008–1,134 | 38 | 652–1,204 | 2,052–2,314 | 超過 |
| GCP Cloud Run Jobs 8/16（$0.6336） | 570–653 | 1,064–1,198 | 41 | 688–1,272 | 2,167–2,443 | 超過（ビルドのみ C なら $41） |
| E2B（$0.6624、別途 **Pro $150/月**） | 596–682 | 1,113–1,252 | 42 | 719–1,329 | 2,265–2,554 | 超過（構成の提供も未確認） |
| Daytona（$0.6673） | 601–687 | 1,121–1,261 | 43 | 725–1,339 | 2,282–2,573 | 超過 |
| Blaxel（$0.6706） | 604–691 | 1,127–1,267 | 43 | 728–1,346 | 2,293–2,586 | 超過 |
| Sprites（8CPU+16GB+50GB hot を常時使用と仮定 $0.692） | 623–713 | 1,163–1,308 | 44 | 752–1,389 | 2,367–2,669 | 上限値（下記 4.6） |
| Modal（$0.952、disk・snapshot 別） | 857–981 | 1,599–1,799 | 61 | 1,034–1,911 | 3,256–3,671 | 超過 |
| Lambda MicroVMs 8/16（$1.0089） | 908–1,039 | 1,695–1,907 | 65 | 1,096–2,025 | 3,450–3,890 | 超過 |
| CodeBuild Large（$1.20） | 1,080–1,236 | 2,016–2,268 | 77 | 1,303–2,408 | 4,104–4,627 | A〜E 超過。**C（ビルドのみ）なら $77** |
| **Vercel Sandbox**（CPU 全使用 $1.3632、暫定。CPU は active 時のみ課金、RAM 割当だけでも $0.339/時 → A $305–349） | 1,227–1,404 | 2,290–2,576 | 87 | 1,480–2,736 | 4,662–5,257 | 超過（実際の CPU 稼働率で下がるが A の下限でも予算超過） |
| Depot（$1.44） | 1,296–1,483 | 2,419–2,722 | 92 | 1,564–2,890 | 4,925–5,553 | 超過（+$20/月プラン） |

目標サイズ未達のため試算に入れない: Cloudflare（標準最大 4/12/20 GB）、AgentCore Code Interpreter（2/8/10 GB。$0.255/時）、E2B Hobby。Runloop は除外。Nitro Sandboxes は追加料金なしで、費用は下層 EC2 に従う。

（Hetzner CAX31 の USD は €×1.15 の仮定。他は表の時間単価 × VM 時/月。端数は四捨五入。）

#### C の感度（「観測時間のまま」は参考ケースであり、上下のどちらとも言えない）

請求時間が観測（64 VM 時/月）の何倍になると月 $200 に達するか（`200 ÷ 時間単価`。同期・起動・cache 復元・分単位切上げ・待機の時間は未測定なので倍率として示す）。

| 候補（時間単価） | $200 に達する請求時間/月 | 観測 64 時間の何倍か |
|---|---:|---:|
| Fargate ARM（$0.316） | 約 633 時間 | 約 9.9 倍 |
| Fargate x86（$0.395） | 約 506 時間 | 約 7.9 倍 |
| Cloud Run Jobs（$0.6336） | 約 316 時間 | 約 4.9 倍 |
| CodeBuild Large（$1.20、分単位切上げ） | 約 167 時間 | 約 2.6 倍 |
| Vercel（CPU 全使用 $1.3632） | 約 147 時間 | 約 2.3 倍 |
| Depot（$1.44） | 約 139 時間 | 約 2.2 倍 |

CodeBuild/Vercel/Depot は観測時間の約 2.2〜2.6 倍で上限に達するため、分単位の丸め・再ビルド・パイプライン化で容易に超え得る。Fargate や Cloud Run Jobs は余裕があるが、cache 復元を含めた実測がないと結論は出せない。

### 4.4.1 推奨候補の保持・復元込みの総額判定（シナリオ A、月額 USD）

前提: 自メモの「平均同時存在 lane ≈ 7.0」（§4.5。過大評価の可能性）を保持する仮定。EBS gp3 は材料の $8/100 GB 月、約 $4/50 GB 月。**Azure managed disk・GCE PD・Hetzner volume/snapshot の単価は材料になく未確認**なので、「EBS 同額」を**仮定**した参考値にとどめる。通信・NAT・IPv4・snapshot 単価・Spot 中断の再実行はどの行も未算入。

| 候補 | compute 小計 | 保持・復元を含む試算 | 未確認費用 | 判定 |
|---|---:|---|---|---|
| EC2 c7i.2xlarge Spot | 135–154 | 7 lane × 100 GB EBS = +$56 → **$191–210**（50 GB なら +$28 → $163–182） | 通信・NAT・IPv4 $3.65/個·月・EBS snapshot・Spot 中断復旧 | **条件次第**（100 GB 保持で上限をまたぐ） |
| EC2 c7g.2xlarge Spot（Arm） | 157–180 | +$56 → $213–236（50 GB: $185–208） | 同上 + Arm 互換 | **条件次第**（50 GB の場合のみ境界、100 GB は超過） |
| GCE c3-standard-8 Spot Iowa | 129–147 | PD 単価未確認。EBS 同額を仮定すると +$28〜56 → $157–203 | PD 単価・snapshot・通信・Spot 中断 | **条件次第** |
| Azure F8s v2 Spot | 68–78 | managed disk 単価未確認。EBS 同額を仮定すると +$28〜56 → $96–134 | disk 単価・snapshot・通信・Spot eviction | **条件次第**（仮定上は $200 以下だが disk 単価未確認） |
| Hetzner CAX31 時間課金（Arm、160 GB） | 35–40 | (i) 実働分のみ課金: lane 停止時にサーバを**削除し snapshot/volume から再作成**。snapshot/volume 単価は未確認。(ii) 状態をサーバごと保持（存在中は課金）: 7 台 × 月上限 €20.99 ≈ **$169**（月上限を適用した場合。上限を適用しない時間課金の合計は lane 存続中ずっと起動の $194） | snapshot/volume 単価・IPv4・転送。160 GB でプール不可、Arm 未検証 | **条件次第**（(i) は削除・復元の実装と未確認単価に依存、(ii) は $169〜194 で境界） |
| Hetzner CPX42 時間課金 | 115–132 | (i) 削除・再作成前提。(ii) サーバ保持: 7 台 × €69.49 ≈ **$559** | snapshot/volume 単価・IPv4 | **条件次第**（(ii) は超過） |
| Koyeb Standard | 207–237 | — | — | **超過** |
| **固定費型 CPX42×1／×2／CCX33×1** | 月額固定 $80／$160／$159 | 保持費用は上記に含まれる（サーバのローカル disk）。ただし**プール容量は 320 GB を超える（§1.1）** | 追加 volume 単価・IPv4・転送。収容数・同時ビルド制御は未検証 | **条件次第**（金額は収まるが容量・収容性が条件） |

結論: 保持・復元を含めると、無条件に「収まる」候補はない。推奨候補の判定はすべて**条件次第**で、条件を解消するには「削除・再作成と状態復元の実装」「disk/volume/snapshot 単価の確認」「プール縮小または追加 disk」「収容数の実測」が必要。

### 4.5 ストレージ・snapshot・転送・基本料金（入れられる範囲）

- **lane の平均同時存在数**（停止中のディスク保持量の目安）: 167.45 VM 時/日 ÷ 24 = **約 7.0 lane**（close 時刻でなく最終活動までなので過大評価の可能性）。
- **EC2 EBS gp3**: 100 GB = $8.00/月（東京 $9.60）。7 lane 分を保持なら 7×$8 = **約 $56/月**（50 GB なら約 $28）。snapshot 単価は材料に無く未確認。
- **Fargate**: ephemeral 合計 100 GiB で +$0.009/時（80 GiB 追加分）。永続は別。**Cloud Run Jobs**: Iowa の ephemeral disk $0.000109589/GiB 時。
- **Lambda MicroVMs snapshot**: suspend 書込 $0.0038/GB、resume 読込 $0.00155/GB、保存 $0.08/GB 月。16 GB の 1 サイクルは $0.0608 + $0.0248 = **$0.0856**。サイクル数が不明（仮に 1,030 回/月なら約 $88）、保存は 7 lane×32 GB×$0.08 ≒ $17.9/月。イメージ保存は最低 1 週間。
- **Fly volume**: $0.15/GB 月（50 GB = $7.5/月、7 lane で約 $52）、snapshot $0.08/GB 月。**Sprites**: hot $0.000683/GB 時、cold $0.000027/GB 時（50 GB の cold は約 $1/月、7 lane で約 $7）。
- **Blaxel**: volume $0.12/GB 月（50 GB で $6/月）、snapshot $0.20/GB 月、egress 込み。**Namespace**: persistent $0.20/使用 GB 月。**Northflank**: 永続 disk $0.11657/GiB 月。
- **Hetzner**: 停止中も課金（存在する限り）。IPv4・転送は別。
- **EC2**: public IPv4 $3.65/月/個。NAT・egress は別（未試算）。
- **基本料金（月額、上表に未算入）**: E2B Pro $150、Depot Developer $20、Cloudflare Workers Paid $5、Namespace Devbox Plus $250（掲載）、Runloop Pro $250（除外）、Morph Team $40/Scale $250（MCU 込み）、Modal Starter は $0 + $30 credit。
- **転送**: 同期（§5）で数百 MB〜数 GB/lane を送る場合の egress 課金は未試算。

### 4.6 実使用量課金・baseline+burst の例（推測）

- **Sprites（使用量課金）**: CPU 平均使用 0.8 vCPU（10%）、RAM 使用 4 GB、hot storage 50 GB なら 0.8×0.0385 + 4×0.021875 + 50×0.000683 = **$0.1525/時**。A: 137〜157、これにビルド burst（C の 64 時間 × (7.2×0.0385 + 12×0.021875 = $0.54/時) = $35）を足して **$172〜192**。B は $291〜323。**16 GB RAM の利用保証が未確認のため推測。**
- **Lambda MicroVMs baseline 1 vCPU/2 GB + burst**: baseline $0.1261/時 × 900〜1030 = $113〜130、burst 64 時間 × (1.0089−0.1261 = $0.883/時) = $57 → **$170〜187**（B: $269〜295）。**burst 課金の細則に依存し、自動スケール上限の矛盾が未解消。**

### 4.7 固定費型（Hetzner 等）と同時数の収容

需要の整理: **平均同時 1.25〜1.43、直近 5 日は 4.8〜5.4、分単位ピーク 20〜21（12-02）**。Cargo 処理は観測できた範囲で活動時間の約 2〜7%（command 削除による欠損あり）。

**収容数は集計からは導けず、未検証**: 全 run の Cargo 比率に同時 lane 数を掛けても、ビルド同士が重なる頻度（lane 内のビルド重複・複数 lane の同時ビルド・タイミングの相関）は分からない。固定費型の収容判定には **lane 内/lane 間のビルド重複の分単位集計、または実機での同時ビルド実測**が必要。したがって、ピークに合わせて 160 vCPU を確保する必要があるか否かも現時点では言えない。同時ビルドの制御についても、既存 `ShellCpuBudget` は CPU 帯域の集約上限（`crates/sandbox/src/cpu_budget.rs:1,49–79`）であって、ビルドの直列化・同時数制限ではないため、排他/キューは別途設計が要る（未検証）。

**容量**: ビルドプールは約 348 GiB（≈ 374 GB。§5.2）。下表の現行価格構成はどれも disk がこれ未満（CPX42 320 GB、CAX31 160 GB。CCX33 は未確認）で、**そのままではプールが載らない**。縮小プール（作業集合のみ + GC。目標容量は推測で未実測）か追加 volume（単価未確認）が前提。

| 構成 | 月額 | 収容の考え方（未検証） | 懸念 |
|---|---:|---|---|
| Hetzner CPX42 ×1（8/16/320 GB） | €69.49 ≈ **$80**（検索結果ベース） | lane = コンテナ/microVM、CPU は共有。同時ビルド数の制御は別途設計 | **プール 348 GiB が 320 GB に載らない**（縮小要）。RAM 16 GB は多数 lane のピークに不足（推測）。収容数は未実測 |
| **Hetzner CPX42 ×2** | €138.98 ≈ **$160** | 2 台で分散、片系障害時は残りで縮退 | 各ホストにプールを持つので**各台の 320 GB に収める必要**（共有する設計は別途）。ディスク二重 |
| Hetzner CCX33 ×1（専用 8/32） | €138.49 ≈ **$159**（検索結果ベース） | 専用 vCPU、RAM 32 GB | **disk 容量は未確認**（プランの表で要確認） |
| Hetzner CAX31 ×2（Arm 8/16/160 GB） | €41.98 ≈ **$48**（参考値。推奨価格帯に含めない） | 最安 | **Arm 互換未検証**、160 GB ではプール不足（大幅な縮小が必要） |
| Hetzner AX（専有、64 GB/2×512 GB NVMe） | **現行価格未確認**（旧 €46.19/月 + €39。**旧価格は見積もりに使わない**） | 1 台でプール常駐＋多数 lane の可能性。8 コア 16 スレッドは「8 vCPU lane ×2 専有」ではない | 現行価格・在庫の確認が先。オークションは個体差、HW 障害時の復旧 |
| **1 台固定 + 超過分のみ時間課金 VM** | €69.49 + 超過 VM 時 × €0.1114 | 上限を超えた lane だけ一時 VM | 超過時間は本メモの集計では未算出（`同時 lane 数 − 容量` の分単位集計が追加で必要）。一時 VM にプールをどう持たせるかも未設計 |

**固定費型の方針（条件付き）**: 月額は動かないので、利用が E（直近 5 日の水準）まで伸びた場合の compute 小計では従量型（Spot 最安でも $259〜674）を下回る見込み（$80〜160）。ただし**この比較は容量（プール縮小または追加 disk）と収容数・同時ビルド制御が満たされることが前提で、いずれも未検証**。

---

## 5. ローカル同期に必要なもの

### 5.1 Nix dev shell（flake・LIBCLANG/CEF・cargo fork）

- ビルド環境は Nix dev shell が前提（`docs/development.md`）。`flake.nix` は `turtton/cargo` を `v0.103.0-9-turtton.5` に pin し（`flake.nix:22–23`）、既定 dev shell は fork、`upstream-cargo` shell は upstream Cargo + sccache を使う。fork は `turtton.5` 以上が必要（共有 pool の GC 競合修正）。`LIBCLANG_PATH`、`CEF_PATH`、`LD_LIBRARY_PATH` は dev shell が設定する（sandbox は継承しないので `sandbox-build` skill 経由で明示）。
- `sandbox-build` wrapper は `nix print-dev-env --offline` から環境を復元し、必要に応じ process-guard bundle を用意する（`.agents/skills/sandbox-build/SKILL.md`）。**VM には少なくとも、対応する Nix store/flake inputs、Rust・native build 依存、対象に応じた libclang・CEF・ランタイムライブラリ、guard bundle が要る。オフライン使用には入力の事前配置が必要。**
- クラウド側の選択肢: (a) **flake.lock を固定した VM image/snapshot に Nix store を焼き込む**（lane 起動 = snapshot 復元）、(b) 起動時に `nix develop` を実行して substituter から取得（初回は遅い）、(c) 自前 binary cache を置く（Cachix 等。**費用・認証は未調査**）。CEF 配布物は別途取得（`scripts/setup-cef.sh`）。
- **Nix を正式にサポートする製品は統合報告でも確認できなかった**（汎用 VM に Nix を入れられることと製品サポートは別。devcontainer は DevPod と Coder で公式確認）。**VM 型（固定費型・Spot）は Nix 導入の自由度が高い。microVM SaaS はカスタム image の可否を要確認。**
- アーキテクチャ: Arm（Lambda MicroVMs、CAX、Graviton、Fargate ARM）を使う場合は Nix 全体と CEF が aarch64 で動くか未検証。

### 5.2 cargo の共有ビルドプール（約 348 GiB）

実測の前提: `~/.cargo/targets` は約 **348 GiB**（evorch-a24028d2 が **303 GiB**、shared-deps **36 GiB**。`du` は前任 worker による）。これは**過去の全 worktree/コミットの累積**で、1 つの commit のビルドに必要な作業集合はこれより大幅に小さい（**推測**。実測が必要）。

fork は `CARGO_TARGET_DIR` を無視し、`${CARGO_HOME:-~/.cargo}/targets/<workspace>-<hash>/` に中間成果物、`shared-deps/` に依存を置き、内容キーで worktree 間共有する。共有 pool の全利用者は `turtton.5` 以降が必要で、並行ビルド中の無指定 `cargo clean` は避ける。新 worktree でも (1) コンパイル時パス env を使うユニット、(2) mtime フォールバックのファイルは再ビルドされる。upstream shell は checkout ごとの `target/` と `RUSTC_WRAPPER=sccache` を使い、複数 checkout で単一 `CARGO_TARGET_DIR` を共有しない（`docs/development.md`）。

| 選択肢 | 概要 | 長所 | 短所 |
|---|---|---|---|
| **A. サーバ常駐プール（固定費型）** | 専有/大 VM のローカル NVMe にプールを持ち、全 lane が read-write で共有 | 一番単純、cold start なし | サーバ 1 台に依存、並行 GC の整合（`turtton.5` 以上）。**現行価格の候補は disk が 348 GiB 未満（§4.7）なので、縮小プールか追加 volume が前提** |
| **B. プール snapshot から復元** | EBS/PD snapshot（lazy load）、または SaaS snapshot に焼く | lane 起動が均一 | 348 GiB の lazy 復元は初回遅い（**未測定**）。snapshot 保管料。古い GC 対象の肥大 |
| **C. 作業集合だけを golden snapshot に** | main の最新 commit 1 つ分のビルドを済ませた image を定期更新 | 小さく速い。差分だけ再ビルド | 更新ジョブの運用。mtime/パス env で再ビルドされる分は残る |
| **D. sccache + remote cache（S3/GCS 等）** | `upstream-cargo` shell が前提 | 追加サーバ不要 | **fork の shell は sccache を使わない**。**sccache は workspace crate・proc-macro・build script をキャッシュしない**（`docs/development.md`）＝大型 workspace で効きにくい。cache 10 GiB 既定 |
| **E. ビルド結果のみ持ち出す（binary artifact）** | CI 型：ビルド・テストをリモート専用 runner（CodeBuild / Cloud Run Jobs / Fargate）で行い、結果だけ戻す | プール不要 | lane の対話性が下がる。cache の置き場を別に設計する必要（C シナリオ） |
| **F. 外部 FS（EFS/S3 Files）上に target** | Lambda MicroVMs の 32 GB 制限回避 | 容量を稼げる | **小ファイル・rename・ロックでの性能が未検証**。cargo の incremental との相性が不明 |

**推奨（暫定）**: 固定費型は A、従量型は C（定期更新の golden snapshot）＋ B。F は実測してから。プールの定期トリミング（fork の GC）も併用。

### 5.3 git worktree と未 push/未コミット変更の転送

**現行の worktree の位置づけ**: ADR 0031 で旧 runtime 管理 worktree は廃止され、作成場所・時期・掃除はエージェントと skill（`worktree-pr`）の責務（`.worktrees/` は配置例。並列 Worker を分けることも runtime の強制ではない）（`intents/evorch/decisions/0031-remove-isolated-workspaces.md:27–35,56–58`）。lane brief の `workspace`（`branch`/`worktree`/`notes`）は**宣言**であり、場所の予約・排他・権限拡大をしない（`crates/event-bus/src/lane.rs:203–232`、`crates/runtime/src/meta/lanes.rs:487`）。lane の保存レコードは lane 自身の `thread_id`、作成元の `origin_thread_id`、任意の `lead_thread_id` を持ち、thread と lane は同一識別子ではない（`crates/storage/src/lanes.rs:81–89`）。**lane close は run 停止・thread/worktree 削除・lane detach を行わない**（`crates/runtime/src/lane_close.rs:1–7`）。→ リモート VM の停止・削除は lane close と別に設計しないと**停止忘れ課金**になる。GUI は thread の `active_root`（ローカルパス）をそのまま開く（`crates/gui/src/core_client/local/context.rs:60-100`。ローカルに無い worktree は欠落扱い）。**リモート実行ではこのパス前提が崩れる。**

| 方式 | 何を運ぶか | 長所 | 短所 |
|---|---|---|---|
| **git bundle** | 基準 commit からの未 push commit | 履歴を保ったまま 1 ファイル、PR 前でも可 | 未コミット変更・untracked は別途 |
| **push to remote（専用 ref/branch）** | commit、`.git` 全体 | 標準的、リモートから fetch 可 | GitHub への push 権限を VM/ローカルに要する。公開範囲に注意（private repo） |
| **patch/diff（`git diff` + untracked）** | 未コミット変更 | 小さい、内容を UI に表示しやすい | バイナリ・symlink・権限・LFS・submodule の扱い |
| **ローカルフォルダ送付 / rsync / mutagen** | working tree 全体 | ignored も運べる。DevPod は開始時にフォルダ同期、mutagen は継続同期（`two-way-safe`、競合は記録） | **`.git`・`target/`・secret・symlink の除外規則が必要**。双方向は競合が増える |
| **ワークツリーごと VM 内で clone（GitHub から）** | 基準 commit のみ | 最もシンプル（Codex Legacy・Claude 通常経路・Jules 過去仕様） | 未 push/未コミットは持ち込めない（Claude は未 push/未コミットが含まれないと明記） |

**推奨（暫定）**: 入力は「基準 commit + 未 push commit（bundle または専用 ref）+ 未コミット差分（patch）」の **片方向 snapshot**、出力は「commit 群（fetch）+ working-tree diff」。**常時双方向同期を既定にしない**（Amp 型の追従は後付けのオプション）。Amp の学び: 追従中にローカル編集しない、linked worktree で同一 branch が使えなければ detached、複数 repo は主 repo のみ。**未コミット/untracked/ignored/submodule/LFS の転送範囲は各製品で未確認**なので、evorch 側で明示ルールを定義する。

### 5.4 認証情報

**現行コードの前提**: provider 設定は環境変数参照を持つ（既定例 `ANTHROPIC_API_KEY`、`OPENAI_API_KEY`。`crates/config/src/types/provider.rs:237,900`）。Codex/Claude の OAuth token bundle は `CredentialStore` 内の単一 JSON として保存され、config や GUI state には置かれない（`crates/routing/src/factory.rs:32–37,68–80`）。ファイル実装は `credentials.json`（ディレクトリ `0700`、ファイル `0600`）で、keychain feature 有効時の通常 `open_default` は keychain 不可ならファイルにフォールバックする（keychain-only の別入口は平文フォールバックなし。`crates/sandbox/src/credential.rs:38–75,111–149`）。通常の bwrap はホスト環境を継承せず、`HOME` 等を private な `/tmp/home` にし、環境変数の基礎 allowlist は `PATH`・`TERM`・`LANG`・`LC_ALL`（明示追加は可）なので、API キーが通常の環境継承で自動的に渡るわけではない（ただし明示 bind・追加環境まで含めた無条件の非露出は主張できない。`crates/sandbox/src/exec.rs:167–180`、`crates/sandbox/src/bwrap.rs:213–227,262–263`）。

shell の `network` はファイル境界・private HOME・フィルタ環境を維持し、`unsandboxed` は隔離を外して evorch プロセスの環境を継承する。どちらも justification と実行前レビュー（自動またはユーザー応答）が必要で、`gh`・認証付き git push・署名付き commit は必要なホスト認証情報・設定・socket に応じてこの経路を使う整理（コマンド名だけによる一律承認ではない。`crates/tools/src/tools/shell/guidance.rs:3`）。**リモート shell でも `network`/`unsandboxed` の承認セマンティクスを保つ設計が必要**（リモート側に認証情報を置かない方針なら、これらは「ローカルで実行する」操作として残る）。

| 対象 | 場所の選択肢 | 推奨と理由 |
|---|---|---|
| **provider 認証（Claude/OpenAI 等）** | (a) VM に置く、(b) **ローカル core が保持し、VM は proxy 経由で使う** | **(b) を推奨**。evorch には既に、ネットワーク無し・Unix socket の egress relay（allow-list 付き CONNECT のみ）で推論子プロセスを動かす設計がある（`crates/sandbox/src/egress.rs`、`inference.rs`: 資格情報は環境変数で渡し argv に出さない、ADR 0048）。同型の思想で、リモート側は資格情報を持たず、ローカルの core が呼ぶのが最も漏洩面が小さい。先行事例では Claude cloud が git 資格情報・network secrets を sandbox 外に保持して proxy が付与する（(b) 型）、Devin は環境変数注入、Codex Legacy は setup 時のみ。(a) は **サブスクリプション OAuth トークンを第三者クラウドに置くことの規約適合は未確認** |
| **gh（GitHub）** | リポジトリ限定の短命トークン（fine-grained PAT / GitHub App installation token）を VM に注入、または VM から push させずローカルへ fetch | **最小権限・短命**。push はローカルが行う方式なら VM に GitHub 資格情報は不要 |
| **署名鍵（GPG）** | VM に置かない。(a) VM は未署名 commit を作り、**ローカルへ取り込む際に再署名**（`rebase --exec 'git commit --amend -S'` 等）、(b) gpg-agent の extra socket 転送、(c) GitHub API 経由の web-flow 署名 | **(a) を推奨**（AGENTS.md は「署名つき・GitHub で verified」を要求。署名鍵を VM に置く必要がない。再署名は commit SHA が変わる点に注意） |
| **sandbox 内の network 制御** | 既存の `NetworkPolicy`/egress の方針をリモートでも維持 | リモート VM は**既定 deny + allow-list**（SaaS の egress policy を使うか、VM 側 FW）。クラウド metadata・短命認証情報・lane 間分離も確認。**通信先の表示**（どの provider/ログがどこへ行くか）を UI に出す |

注: provider の `anthropic-subscription` は Claude Agent SDK バックエンド経由（ADR 0048）。リモート core 化する場合は SDK 子プロセスと egress relay もリモートに置く設計が要る。Claude Agent SDK 固有の認証受け渡しは未確認。

---

## 6. evorch での見せ方（案）

### 6.1 thread 単位か lane 単位か

| 観点 | thread 単位 | lane 単位（**推奨**） |
|---|---|---|
| 作業の隔離単位 | thread は会話。作業ツリーとは 1:1 でない（project root を使う thread もある） | lane は brief・branch/worktree・report を持つ単位（`LaneRecord`: `crates/storage/src/lanes.rs`） |
| 同期するもの | 範囲が曖昧（project root 全体？） | **worktree 1 つ**と基準 commit が明確 |
| 起動/停止のタイミング | 会話ごとで細かすぎる | lane の start/stop/resume（`resume_stopped_lane`、`recover_lanes_on_startup`）に自然に乗る |
| コスト単位 | 見えにくい | lane 単位で「実働時間 × 単価」を表示できる（§4 の集計と同じ粒度） |
| 実績 | lane 作成 9.39/日（活動日平均）、同時 1.25〜1.43 | 同左 |
| リスク | — | lane 内の複数 run/subagent が 1 つの VM を共有する設計が必要。lane close は VM を止めない（§5.3） |

**推奨**: **lane を実行環境の単位**にする（`execution_target: local | remote` を lane の属性に）。thread の会話履歴・DB・認証はローカルに残し、**実行（shell/ファイル/ビルド）だけを lane 単位でリモート**へ。project root を使う thread は当面ローカルのまま。

### 6.2 UI の案

1. **起動時に「何を送るか」を見せる（manifest プレビュー）**: 基準 commit SHA、未 push commit 数、未コミット変更のファイル一覧とサイズ、除外されるもの（`.env`、secret パターン、`target/`、巨大ファイル）、使う環境（image/snapshot の ID と作成日）、リージョン、egress 許可先、**VM に置かれる資格情報の一覧**、見積り（想定 $/時と上限）。ユーザーが項目を外せて、承認して初めて送信。通常の branch clone では「ローカルだけの変更は見えない」ことを警告する。
2. **環境ビルドと snapshot**: 「環境ビルド」は lane と独立の操作（ビルド済み golden image/snapshot を作る）として見せ、各 lane は snapshot から開始（起動 = 復元）。snapshot の更新日・flake.lock ハッシュ・どの commit のビルド済みかを表示し、古い場合は警告。lane に build ID・setup ログを紐付け、build 失敗時のポリシー（直近の成功 build／起動停止）を明示する。
3. **結果の戻し方（選択式）**: (a) **branch/PR**（push して PR）、(b) **patch**（ローカルで確認して適用）、(c) **ローカル worktree 適用**（Amp の `--apply` 型。取り込み先が clean か検査、衝突時は停止）、(d) 追従ミラー（任意・後付け）。signed commit の要件があるため、取り込み時の再署名を一操作として提供。
4. **コスト表示**: lane ごとに 起動中時間（VM 時）× 時間単価 + ストレージ + snapshot、月累計と予算（$100〜200）に対する進捗、停止忘れ警告（idle 継続の自動停止。lane close とは独立に VM を止める）。固定費型では「稼働率」と「同時 lane/容量」を表示。
5. **状態の見せ方**: lane の実行場所（Local/Remote）、provider、起動状態（building/running/paused）、同期の方向（in/out）、**推論・ログの送信先**（Amp の教訓。checkout の場所、agent loop、推論先、ログ保存先、secret 保持先は別々に表示）。
6. **キャッシュ契約**: リモート有無でツールのカタログ・スキーマ・順序を変えない（`AGENTS.md` の Cache correctness gate）。差し込みは**ツール定義を増やさず既存ツールの実行経路の下**で行う。

### 6.3 現行コードの差し込み候補（3 つ）

現行方針では lane/thread ごとの worktree 自動割り当てはなく、リモート化では **shell の `Sandbox` だけを置き換えても、ホストプロセス内で動くファイル系ツールは一緒に移動しない**ことが主要な境界になる。以下は実装からの設計上の整理であり、既存のリモート機能を意味しない。

| # | 境界 | 根拠ファイル | 内容 | 長所 | 短所 |
|---|---|---|---|---|---|
| **1** | **コマンド起動境界** | `crates/sandbox/src/exec.rs:119`（`trait Sandbox { fn wrap(&self, CommandSpec) -> Result<WrappedCommand, _> }`。`with_network_access` を持ち、未対応実装は fail closed）、`crates/tools/src/tools/shell.rs:547`（shell が `wrap` → `preflight` → `jobs.start`）、`crates/tools/src/tools/shell/guidance.rs:3`、`crates/tools/src/tools/git_diff.rs:107`、`crates/tools/src/post_edit.rs:507`、`crates/runtime/src/runtime.rs:360`（`trait SandboxFactory::build(policy, mounts)`）、実装は `crates/runtime/src/network.rs:70-95`、呼び出しは `crates/runtime/src/agent_loop.rs:~839` | `RemoteSandbox`（`wrap` が `ssh host -- …` や SaaS の exec を表す `WrappedCommand` に包む）を `SandboxFactory` が lane に応じて返す。**`wrap` は同期 API でローカル起動する `WrappedCommand` を返すため**、実際の遠隔起動・ジョブ管理・ローカル preflight の扱いも対象になる。`DirectSandbox` は明示 opt-out 用で production 構築向けではない | 変更が小さく、ガード・PTY・ledger の既存経路（`WrappedCommand::to_owned_command`、process-guard）を再利用。**シナリオ C（ビルド切り出し）に最適** | **ファイル系ツール（read/write/edit/grep/apply_patch）はホスト FS を直接見る**（例: edit は `std::fs::read_to_string`（`crates/tools/src/tools/edit.rs:183`）、grep は `std::fs::File`（`crates/tools/src/tools/grep/search.rs:9`））ため、シェルだけリモートだとツール間でファイルの不一致が起きる。リモート FS マウント（sshfs 等）または同期が要る |
| **2** | **ツール実行境界** | `crates/tools/src/tool.rs:98`（`trait Tool`）、`crates/tools/src/executor.rs:145–188,239–260`（`ToolExecutor`: 登録・引数スキーマ検証・承認方針・イベント発行、default cwd と workspace/file boundary を保持）、`crates/runtime/src/runtime.rs` の `configured_executor`、`crates/tools/src/file_scope.rs`/`patch_fs.rs`、`crates/sandbox/src/boundary.rs`（`WorkspaceMounts` の root/ro/rw/scratch/allowed） | 標準ツール群（shell・read・write・edit・grep・apply_patch・git_diff）を**リモートの tool agent に RPC**。承認・path scope・出力 bounded（`output.rs`）をローカルで判断し実処理だけリモートにするか、dispatch ごと VM 側に置くか（承認・イベント・出力・workspace boundary をどちらで保持するかの変更が必要） | ファイルとシェルが**同じ場所**を見る。lane 単位の一貫性が高い | 実装が大きい。path scope・approval・LSP・browser・post_edit の再定義が必要。ツールの名前・スキーマを変えないこと（cache gate） |
| **3** | **thread/run 実行境界（core ごとリモート）** | `crates/workbench-client/src/transport.rs:38`（`trait Transport`、実装は `UnixTransport` のみ）、`crates/core-launcher/src/lib.rs`（**ローカル cold start 専用**）、`crates/evorch-core/src/main.rs`（core）、`crates/runtime/src/lanes.rs`（`recover_lanes_on_startup`、`resume_stopped_lane`）、`crates/workbench-host/src/lane.rs:1–21`、`crates/storage/src/lanes.rs:81–89`、`docs/single-core-integration.md`（単一 core 前提の移行記録 ADR 0045。GUI/CLI は Unix socket 経由で core に接続し、「Threat model: remote control」節（L50）に Web/Tailscale 経由の制御の脅威モデルがある。**全体は未精読**） | 新しい `Transport`（SSH 転送/WebSocket）とリモート launcher を足し、lane の run を**リモート core** で動かす。runtime 側を VM に置くので thread binding、lane 通知・状態、provider 認証も境界をまたぐ | provider 呼び出しも FS もシェルも同じ場所、境界が最も素直 | **履歴 DB（SQLite）と資格情報がリモートにできる**（推論の代理ができない）。lead/Orchestrator との lane 間通信（`lane_lead`、mailbox 等）が core をまたぐ。単一 core 前提の設計と衝突する可能性。pre-v1 方針により互換層は不要だが、既存 lane の再開を壊さないこと（AGENTS.md の Compatibility policy） |

**推奨の組合せ（暫定）**: 最初は **#1**（シェルだけをリモートへ。ビルド/テストの切り出し）、lane まるごとの隔離に進む段で **#2**（ツール群のリモート化）を足す。**#3 は独自サービス化の段階で再検討。** provider 認証は #1/#2 ならローカルに残せる。

---

## 7. 段階案

| 段階 | 目的 | 内容 | 判断基準 |
|---|---|---|---|
| **0. 実測（PoC・課金なし/最小）** | 前提の確認 | 8/16 級 VM で evorch の cargo build/nextest 時間、プール復元時間、Nix 起動時間を測る。Lambda MicroVMs の 4/8 vs 16/32、S3 Files 上の Cargo、Sprites の 16 GB 保証、Nitro Sandboxes の起動時間、Fargate/Cloud Run Jobs の起動時間・ephemeral 性能を確認 | 実測時間が許容か、予算内か |
| **1a. 直接サービス連携: ビルド/テスト切り出し** | 価値が高そう（C。観測 Cargo 時間そのままでは安いが参考ケースで、上限でも下限でもない） | `SandboxFactory` に `RemoteSandbox`（差し込み #1）。provider は **SSH 先（固定費型サーバ）を最初の 1 つ**、次に SaaS（Sprites/Morph/Blaxel など）またはバッチ型（Fargate/Cloud Run Jobs/CodeBuild）を 1 つ。入力は片方向 snapshot、出力は log と diff。**ローカル core は従来どおり** | 切り出しで体験が改善するか、月 $100〜200 に収まるか |
| **1b. 直接サービス連携: lane まるごと** | 隔離実行 | ツール実行境界（#2）、lane の `execution_target`、manifest プレビュー、結果の戻し方（branch/PR/patch/適用）、コスト表示 | 日次 lane 数・同時数・コスト |
| **2. provider 抽象** | 取り替え可能にする | Amp 型の `spawn/pause/resume/delete`（snapshot は任意）の provider trait。EC2 Spot、Hetzner、SaaS の 2〜3 実装。コスト台帳・停止忘れ対策 | SaaS が予算に入るか／固定費型が必要か |
| **3. 独自サービス化** | 自前基盤の提供 | 専有サーバ群 + Kata/Cloud Hypervisor/Firecracker での lane microVM、独自の API/snapshot/egress/課金/監視。必要ならリモート core（#3） | 需要・運用負荷。**firecracker-containerd は避ける**（2026-11-10 保守終了） |

pre-v1 の互換方針（内部ストレージは壊してよい）に従い、lane の実行先属性は migration を足さず、ロード失敗は他の lane をブロックしない設計にすること。

---

## 8. ユーザーと議論したい論点

1. **目的の優先順位**: (a) ビルド/テストの切り出し（C: 観測 Cargo 時間そのままなら月数十ドルだが参考値。§4.4 の感度表）、(b) 隔離された安全な実行、(c) 並列数の拡大（ピーク 20〜21 lane）、(d) ローカルを閉じても動かし続けたい、のどれが主目的か。
2. **予算の定義**: 月 $100〜200 は上限か目安か。利用が増えた場合（E: 3,420 VM 時/月）に従量型を許すか、固定費型に寄せるか。
3. **固定費型の許容**: Hetzner 等の専有/共有サーバの自前運用（障害・OS 更新・隔離）を引き受けるか。Arm（CAX）を許すか。
4. **単位**: lane を実行環境の単位にしてよいか。project root を使う thread はローカルのままでよいか。lane close と VM の停止・削除をどう結びつけるか（現行の lane close は run・worktree に触れない）。
5. **同期の既定**: 片方向 snapshot（commit + patch）でよいか。未コミット変更・untracked・ignored の既定（含める/除外）。secret 除外ルール。
6. **認証**: provider はローカル代理（推奨）でよいか。VM に置く場合のサブスクリプション OAuth の規約確認。GitHub 資格情報の範囲、署名は取り込み時の再署名でよいか。
7. **プール**: 約 348 GiB のプールをどう扱うか（縮小して固定費型の disk に載せる／追加 volume／golden snapshot／ビルドのみ持ち出し）。古い worktree 分のトリミングを先にやるか。
8. **結果の戻し方**: branch/PR を既定にするか、patch/ローカル適用を既定にするか。追従ミラー（Amp 型）は必要か。
9. **データの所在**: ソース内容・ログがクラウドや SaaS に出ることの許容範囲。egress の allow-list をどこまで厳密にするか。
10. **SaaS／マネージドの許容**: 8 vCPU/16 GB を確保できない・スペック保証のないもの（Sprites、Namespace Devbox、Morph、Blaxel）を PoC として使ってよいか。ビルド切り出しにバッチ型（Fargate/Cloud Run Jobs/CodeBuild）を使うか。
11. **リージョン**: 日本（Tokyo）か米国か。レイテンシ（対話）と料金（東京は OD で約 26% 高い）のトレードオフ。
12. **コスト表示と上限**: lane ごとの上限、月次の自動停止、停止忘れの扱い。
13. **サービス終了リスク**: SaaS の継続性（Jules・Ona Cloud・Terragon hosted・Runloop の事例）をどう評価するか。provider 抽象を早めに入れるか。
14. **実測の範囲**: 追加で測りたいもの（起動時間、ピーク時の超過 VM 時、アイドル時の実使用 CPU/RAM、ビルド時間の下限の欠損補完、外部 FS 上の Cargo）。

---

## 9. 出典（取得日: すべて 2026-12-04）

### 9.1 AWS
- [Lambda MicroVMs 発表（What's New）](https://aws.amazon.com/about-aws/whats-new/2026/06/aws-lambda-microvms/)、[発表ブログ](https://aws.amazon.com/blogs/aws/run-isolated-sandboxes-with-full-lifecycle-control-aws-lambda-introduces-microvms/)、[Lambda 料金](https://aws.amazon.com/lambda/pricing/)
- [S3 Files / EFS を VPC 外から](https://aws.amazon.com/about-aws/whats-new/2026/11/amazon-s3-files-mount-agents-outside-vpc/)
- [Nitro Sandboxes 発表](https://aws.amazon.com/about-aws/whats-new/2026/11/nitro-sandboxes-eks-ecs-ec2/)、[EC2 ドキュメント](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nitro-sandboxes.html)（原文 403、検索結果ベース）
- [Fargate 料金・構成](https://aws.amazon.com/fargate/pricing/)、[EC2 料金](https://aws.amazon.com/ec2/pricing/)、[EC2 Spot](https://aws.amazon.com/ec2/spot/)、[EBS 料金](https://aws.amazon.com/ebs/pricing/)、[VPC 料金](https://aws.amazon.com/vpc/pricing/)
- [AgentCore quota](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/bedrock-agentcore-limits.html)、[AgentCore 料金](https://aws.amazon.com/bedrock/agentcore/pricing/)
- [CodeBuild 料金](https://aws.amazon.com/codebuild/pricing/)、[compute types](https://docs.aws.amazon.com/codebuild/latest/userguide/build-env-ref-compute-types.html)、[設定](https://docs.aws.amazon.com/codebuild/latest/userguide/create-project.html)（原文 403 のものあり）
- 第三者: [C7g/C8g 比較](https://instances.usage.ai/aws/ec2/compare/c7g.2xlarge-vs-c8g.2xlarge)、[C7i/C7a 比較](https://instances.usage.ai/aws/ec2/compare/c7a.2xlarge-vs-c7i.2xlarge)、[東京リージョン](https://instances.usage.ai/aws/ec2/region/ap-northeast-1/)、[c7i.4xlarge Spot](https://instances.usage.ai/aws/ec2/c7i.4xlarge/spot)、[c7g.4xlarge Spot](https://instances.usage.ai/aws/ec2/c7g.4xlarge/spot)、[c8g.4xlarge Spot](https://instances.usage.ai/aws/ec2/c8g.4xlarge/spot)、[EBS（AWS 日本語資料）](https://pages.awscloud.com/rs/112-TZM-766/images/AWS-Black-Belt_2024_Amazon-Elastic-Block-Store-Basic_1209_v1.pdf)

### 9.2 GCP / Azure
- Google: [Cloud Run 料金](https://cloud.google.com/run/pricing)、[Cloud Run CPU](https://docs.cloud.google.com/run/docs/configuring/jobs/cpu)、[task timeout](https://docs.cloud.google.com/run/docs/configuring/task-timeout)、[quota](https://docs.cloud.google.com/run/quotas)、[実行環境](https://docs.cloud.google.com/run/docs/configuring/execution-environments)、[Agent Sandbox on GKE](https://docs.cloud.google.com/kubernetes-engine/docs/concepts/machine-learning/agent-sandbox)、[Compute Engine 料金](https://cloud.google.com/compute/vm-instance-pricing)、[Spot VM](https://cloud.google.com/spot-vms)、[Spot VM 料金](https://cloud.google.com/spot-vms/pricing)、[Cloud Workstations](https://cloud.google.com/workstations)、[Workstations 料金](https://cloud.google.com/workstations/pricing)
- 第三者: [GCE 東京](https://instances.usage.ai/gcp/compute/region/asia-northeast1)、[GCE Iowa](https://instances.usage.ai/gcp/compute/region/us-central1)
- Azure: [Container Apps 課金](https://learn.microsoft.com/azure/container-apps/billing)、[session pool](https://learn.microsoft.com/en-us/azure/container-apps/session-pool)、[custom container sessions](https://learn.microsoft.com/en-us/azure/container-apps/sessions-custom-container)、[Sandboxes 概要](https://learn.microsoft.com/en-us/azure/container-apps/sandboxes-overview)、[ACI 上限](https://learn.microsoft.com/en-us/azure/container-instances/container-instances-resource-and-quota-limits)、[ACI 料金](https://azure.microsoft.com/en-us/pricing/details/container-instances/)、[Azure VM 料金](https://azure.microsoft.com/en-us/pricing/details/virtual-machines/linux/)、[Spot VM](https://azure.microsoft.com/en-us/products/virtual-machines/spot)、[Dev Box](https://azure.microsoft.com/en-us/products/dev-box)、[Dev Box 料金](https://azure.microsoft.com/en-us/pricing/details/dev-box/)
- 第三者: [D8s v5](https://whichvm.com/azure/d8s-v5)、[F8s v2](https://whichvm.com/azure/f8s-v2)

### 9.3 sandbox SaaS / VM / 自前
- [Morph 料金](https://cloud.morph.so/web/subscribe)、[Morph docs](https://cloud.morph.so/docs/developers)、[Morph Python SDK](https://github.com/morph-labs/morph-python-sdk)、[Morph snapshot API](https://cloud.morph.so/docs/api-reference/snapshot-instance-instance-instance-id-snapshot-post)
- [Modal 料金](https://modal.com/pricing)、[Modal resources](https://modal.com/docs/guide/resources)、[Modal snapshots](https://modal.com/docs/guide/sandbox-snapshots)、[Modal sandboxes](https://modal.com/docs/guide/sandboxes)
- [Daytona billing](https://www.daytona.io/docs/billing)（検索結果ベース）、[Blaxel 料金・仕様](https://blaxel.ai/pricing)、[Namespace 料金](https://namespace.so/pricing)、[Namespace Devbox](https://namespace.so/devbox)
- [Fly 料金](https://fly.io/pricing/)、[Fly Machines API](https://fly.io/docs/api/machines/)、[Fly Sprites](https://fly.io/sprites/)
- [E2B 料金](https://e2b.dev/pricing)、[Vercel Sandbox](https://vercel.com/sandbox)、[Vercel 料金](https://vercel.com/pricing)（検索結果ベース）
- [Cloudflare Sandbox SDK 料金](https://developers.cloudflare.com/sandbox/sdk/platform/pricing/)、[Northflank 料金](https://northflank.com/pricing)、[Northflank sandbox](https://northflank.com/product/sandboxes)、[Depot Sandboxes](https://depot.dev/docs/sandboxes/overview)
- [Runloop 料金](https://runloop.ai/pricing)、[Runloop 第三者情報](https://sandboxrouting.com/providers/runloop/)、[CodeSandbox SDK 発表](https://codesandbox.stream/blog/codesandbox-sdk)、[第三者レビュー](https://rankagents.app/blog/codesandbox-sdk-review)
- [Koyeb instances](https://www.koyeb.com/docs/reference/instances)、[Koyeb volumes](https://www.koyeb.com/docs/reference/volumes)
- [Hetzner 価格改定](https://docs.hetzner.com/general/infrastructure-and-availability/price-adjustment/)、[cost-optimized](https://www.hetzner.com/cloud/cost-optimized/)、[general-purpose](https://www.hetzner.com/cloud/general-purpose/)、[AX 一覧](https://www.hetzner.com/dedicated-rootserver/matrix-ax/)、[サーバオークション](https://www.hetzner.com/sb/)
- [DigitalOcean](https://www.digitalocean.com/pricing/droplets)、[Vultr（第三者）](https://rackcensus.com/plans?filter%5Bdir%5D=asc&filter%5Bsort%5D=provider&page=28)、[Vultr docs](https://docs.vultr.com/product-overviews/cloud-compute)、[OVHcloud US](https://us.ovhcloud.com/public-cloud/prices/)、[OVH 価格変更](https://us.ovhcloud.com/resources/blog/public-cloud-our-prices-are-changing/)
- [さくらのクラウド サーバ](https://cloud.sakura.ad.jp/products/server/)、[ディスク](https://cloud.sakura.ad.jp/products/disk/)、[API](https://manual.sakura.ad.jp/cloud-api/1.1/)、[ConoHa PDF](https://vps.conoha.jp/pdf/surcharge_price_ja.pdf)、[ConoHa 現行](https://vps.conoha.jp/discountticket/)
- OSS: [Firecracker](https://github.com/firecracker-microvm/firecracker)、[Kata Containers](https://github.com/kata-containers/kata-containers)、[Cloud Hypervisor](https://github.com/cloud-hypervisor/cloud-hypervisor)、[Flintlock](https://github.com/liquidmetal-dev/flintlock)、[firecracker-containerd](https://github.com/firecracker-microvm/firecracker-containerd)

### 9.4 先行事例
- 終了: [Jules 終了告知](https://jules.google/docs/changelog/2026-10-29)、[Jules environment](https://jules.google/docs/environment/)、[Jules changelog](https://jules.google/docs/changelog/)、[Jules CLI](https://jules.google/docs/cli/reference)、[Ona 終了告知](https://ona.com/stories/ona-core-shutdown)、[Ona Agent](https://ona.com/docs/ona/agents/overview)、[Ona 旧 self-hosted](https://ona.com/stories/self-hosted-shared-operational-model)、[Terragon OSS](https://github.com/terragon-labs/terragon-oss)、[bb](https://getbb.app/)
- ホスト型: [Codex Cloud（現行）](https://help.openai.com/en/articles/20001545-using-codex-cloud)、[Codex Legacy environments](https://developers.openai.com/codex/cloud/environments)、[CLI apply issue](https://github.com/openai/codex/issues/15543)、[ChatGPT Pro tiers](https://help.openai.com/en/articles/9793128-about-chatgpt-pro-tiers)、[Claude Code cloud](https://code.claude.com/docs/en/claude-code-on-the-web)、[Claude pricing](https://claude.com/pricing)、[Devin environment](https://docs.devin.ai/onboard-devin/environment/migration)、[Devin self-serve](https://docs.devin.ai/admin/billing/self-serve)、[Devin billing](https://docs.devin.ai/admin/billing)
- Copilot: [Actions 環境設定](https://docs.github.com/en/copilot/how-tos/copilot-on-github/customize-copilot/customize-cloud-agent/customize-the-agent-environment)、[secrets](https://docs.github.com/en/copilot/how-tos/copilot-on-github/customize-copilot/customize-cloud-agent/configure-secrets-and-variables)、[firewall](https://docs.github.com/en/copilot/how-tos/copilot-on-github/customize-copilot/customize-the-firewall)、[個人向け課金](https://docs.github.com/en/copilot/concepts/billing-and-usage/individuals/billing)、[legacy request billing](https://docs.github.com/en/copilot/reference/copilot-billing/request-based-billing-legacy/copilot-requests)
- Cursor/OpenHands: [Cursor builds](https://cursor.com/blog/builds)、[Cursor release notes](https://cursor.com/docs/release-notes/cloud-agents)、[Cursor models & pricing](https://cursor.com/docs/models-and-pricing)、[Cursor self-hosted](https://cursor.com/docs/cloud-agent/self-hosted)、[OpenHands Docker sandbox](https://github.com/OpenHands/docs/blob/main/openhands/usage/sandboxes/docker.mdx)、[OpenHands Enterprise](https://github.com/OpenHands/docs/blob/main/enterprise/index.mdx)、[OpenHands pricing](https://www.openhands.dev/pricing/)
- 橋渡し・自社基盤: [DevPod workspace](https://devpod.sh/docs/developing-in-workspaces/create-a-workspace)、[provider](https://devpod.sh/docs/managing-providers/add-provider)、[credentials](https://devpod.sh/docs/developing-in-workspaces/credentials)、[Coder workspace access](https://coder.com/docs/user-guides/workspace-access/)、[templates](https://coder.com/docs/admin/templates)、[Dev Containers](https://coder.com/docs/admin/integrations/devcontainers/integration)、[Coder Agents](https://coder.com/docs/ai-coder/agents)、[Amp Orbs](https://ampcode.com/docs/orbs)、[Self-hosted Orbs](https://ampcode.com/docs/orbs/self-hosted)、[Warp cloud agents](https://docs.warp.dev/platform/)、[quickstart](https://docs.warp.dev/platform/quickstart/)、[remote control](https://docs.warp.dev/agents/cli-agents/remote-control/)
- 部品・その他: [Sculptor](https://github.com/imbue-ai/sculptor)、[experimental backend](https://github.com/imbue-ai/sculptor/blob/main/docs/help/experimental/container_backend.md)、[container-use](https://github.com/dagger/container-use/blob/main/environment/README.md)、[Conductor cloud FAQ](https://www.conductor.build/docs/cloud/faq)、[Conductor worktrees](https://www.conductor.build/docs/concepts/git-worktrees)、[Factory 料金](https://docs.factory.ai/pricing/individuals)、[VibeKit](https://github.com/superagent-ai/vibekit)、[VibeKit E2B](https://docs.vibekit.sh/supported-sandboxes/e2b)、[Charlie](https://charlielabs.ai/how-charlie-works/)、[Kiro](https://kiro.dev/docs/cloud-sessions/)（本文 403）、[Kiro config sync](https://kiro.dev/docs/web/cloud-configuration/)、[Mutagen synchronization](https://mutagen.io/documentation/synchronization)、[SSH transport](https://mutagen.io/documentation/transports/ssh)、[ignores](https://mutagen.io/documentation/synchronization/ignores/)

### 9.5 社内データ・コード
- 利用実績: 自分の SQLite DB（コピー）を読み取り専用で集計した結果（lane 作成数・存続時間・実働/同時 lane・VM 時、2026-11-04〜12-03 JST）。
- 共有ビルドプール: `~/.cargo/targets` 約 348 GiB（evorch-a24028d2 303 GiB、shared-deps 36 GiB、前任 worker の `du`）。
- リポジトリ内: `docs/development.md`（cargo fork・プール・sccache・CEF）、`docs/single-core-integration.md`、`flake.nix`、`.agents/skills/sandbox-build/SKILL.md`、`intents/evorch/decisions/0031-remove-isolated-workspaces.md`、`0021-bwrap-linux-sandbox.md`、`0008-threat-model-phased-adoption.md`、`crates/sandbox/src/{exec,bwrap,credential,egress,inference,boundary,cpu_budget}.rs`、`crates/tools/src/{tool,executor,post_edit}.rs`、`crates/tools/src/tools/{shell,shell/guidance,edit,grep/search,git_diff}.rs`、`crates/runtime/src/{runtime,network,agent_loop,lanes,lane_close,meta/lanes}.rs`、`crates/storage/src/lanes.rs`、`crates/event-bus/src/lane.rs`、`crates/config/src/types/provider.rs`、`crates/routing/src/factory.rs`、`crates/workbench-client/src/transport.rs`、`crates/workbench-host/src/lane.rs`、`crates/core-launcher/src/lib.rs`、`crates/gui/src/core_client/local/context.rs`。
