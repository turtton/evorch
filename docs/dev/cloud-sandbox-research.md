# クラウド sandbox で thread/lane を動かす構想: 調査メモ（議論用）

> **Decided design:** see [ADR 0056](../adr/0056-cloud-lanes-on-fly-sprites.md) (Accepted, 2026-12-26). This document is the research and PoC evidence record, not the decision record.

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
| **2** | **従量型: Spot VM を lane ごとに起動（Azure F8s v2 / GCE c3 / EC2 c7i の Spot）。ビルドプールは §5.2 の C（作業集合だけの golden snapshot）から lane ごとに復元** | 実働中だけ起動（シナリオ A）、停止中は保持 disk だけ課金 | 利用小計（§4.4。Azure/GCE/c7i の範囲）: A **$68〜154**、B **$127〜283**、E **$259〜577**（E は最安の Azure Spot でも小計だけで超過）。保持費込みの予算判定（§4.4.1）: EC2 c7i Spot は縮小 100 GB/lane の復元で A $191〜210（条件次第。復元費は未算入）、**全プール（約 374 GB/lane）を各 lane に残す代案では A でも $344〜364 で超過**。Azure/GCE は disk 単価未確認で条件次第（EBS 同額は参考値） | 低利用期は最安クラス。ただし Spot 中断・起動時間（未確認）・縮小プールで実際にビルドできる容量（推測・未実測）・復元費（未確認）が運用の肝。中断は lane の「再開可能性」設計（既存の lane 復旧）と相性を要検証 |
| **3** | **SaaS／マネージド（PoC・低頻度用）: lane まるごとなら Sprites / Morph / Blaxel / Daytona など snapshot・pause を持つ SaaS、ビルド切り出しだけなら CodeBuild / Cloud Run Jobs / Fargate** | 実装が最小で済み、体験（pause/resume・fork）が早く試せる | 8 vCPU/16 GB をフルに確保する課金のものは A の利用小計が **$247〜690 以上で超過**（Northflank で $247〜283、Morph Scale プラン換算で約 $250〜290［推測］、Vercel は $1,227〜）。**実使用量課金の Sprites は条件次第で $172〜192（推測）**、Lambda MicroVMs の baseline+burst は $170〜187（推測）。**ビルドのみ（C、観測 Cargo 時間そのままの参考ケース）なら Fargate $25、Cloud Run Jobs $41、CodeBuild $77**（観測時間は上下どちらとも言えず、CodeBuild は約 2.6 倍で $200。§4.4 の感度表） | 予算に収めるには「小さい VM を既定にしてビルド時だけ増やす」か「ビルドだけを送る」使い方に限る。スペック保証（16 GB 確保、8 vCPU 確保）が未確認のものが多い。ビルド切り出しはプール（cache）復元が課題 |

### 1.2 予算判定（月 $100〜200）

**判定規則（本メモ全体でここに 1 回だけ定義）**: 金額は 2 種類を分けて呼ぶ。**利用小計** = VM 時/月 × 時間単価（§4.4。全候補の正本）。**予算判定** = 利用小計に**算入できた保持費**を足し、**未算入項目**を明示したもの（§4.4.1。推奨構成の正本）。本節は両表の要約であり、判定を作り直さない。判定は、既知の小計（算入できた費用）の**下端が $200 超なら「超過」**、**範囲が $200 をまたぐ、または上端が $200 以下でも必要な費用・容量が未確認なら「条件次第」**、全幅が $200 以下で未確認費用もなければ「収まる」（該当なし）。保持費・復元費を足していない表を「保持・復元込み総額」とは呼ばない。

- **A（実働中のみ起動, 900〜1030 VM 時/月）**: 利用小計が全幅 $200 以下 = Hetzner CAX31/CPX42 時間課金、Azure/GCE/EC2（c7i・c7g）の Spot、DigitalOcean（OVHcloud の $194〜222 はまたぐ）。下端が $200 超で超過 = CCX33（約 $230〜263）、Koyeb（$207〜237）、Northflank（$247〜283）以降のマネージド・SaaS・オンデマンド全般（Fargate ARM $284〜、Fargate x86 $356〜、Morph $360〜、E2B/Daytona/Blaxel $600〜、Modal/Depot $850〜、Vercel $1,227〜、CodeBuild $1,080〜、EC2 オンデマンド $261〜368）。**予算判定（§4.4.1）は保持方式で分かれる**: EC2 c7i Spot は、全プール（約 374 GB/lane × 平均 7 lane）を保持すると A でも $344〜364 で超過、縮小キャッシュ 100 GB/lane を復元する方式なら $191〜210 で条件次第（復元費は未算入）。Azure/GCE は disk 単価が未確認で条件次第。Hetzner は削除・再作成と復元費が未確認で条件次第。
- **B（高利用期, 1680〜1890 VM 時/月）**: 利用小計が全幅 $200 以下 = Hetzner CAX31（$64〜73、Arm）、Azure Spot（$127〜143）。他の試算候補は下端が $200 超で超過（CPX42 $215〜243、GCE/DO $240〜270、EC2 Spot $251〜331 ほか）。CAX31/Azure Spot の予算判定は、保持費・復元費の単価が未確認で条件次第（B の保持費込み試算は未実施）。
- **C（ビルド中のみ, 観測 Cargo 時間そのまま約 64 VM 時/月）**: **参考ケース**。利用小計は $2〜92 で、観測時間のままなら試算した全候補が $200 以下だが、観測時間は**下限でも上限でもない**（command 削除による欠損で過少、承認待ち・待機を含み得る点で過大の両方）。同期・起動・cache 復元の時間は含まれない。請求時間が観測の何倍で $200 に達するかは §4.4 の感度表。「ビルドだけをクラウドへ出す」案の予算上の余地は大きそうだが、**結論ではなく実測で確認すべき仮説**。
- **D（lane 作成から最大 8 時間起動, 1086〜2007 VM 時/月）**: 利用小計が全幅 $200 以下 = CAX31（$42〜77）、Azure Spot（$82〜152）。**$200 をまたぐ** = CPX42（約 $139〜258）、GCE c3 Spot/DigitalOcean（$155〜287）、EC2 c7i Spot（$163〜300）、c7g Spot（$190〜351）。下端が $200 超で超過 = OVHcloud 以降。予算判定（§4.4.1。保持量は A と同じ 7 lane に固定した比較）: EC2 c7i Spot は全プール保持 $372〜510、縮小 100 GB/lane $219〜356 でいずれも超過、縮小 50 GB/lane（感度例）は $191〜328 で条件次第。**停止（suspend/stop）できない従量型はこの使い方を避けること。**
- **lane 存続中ずっと起動（上限なし参考, 約 5,024 VM 時/月）**: 利用小計だけで CAX31 時間課金が約 $194（保持費未算入で上限に近い）、Azure Spot が約 $380、他の試算候補は $200 超。
- **E（直近 5 日の水準が継続, 3,420〜3,856 VM 時/月）**: 利用小計が全幅 $200 以下なのは CAX31 時間課金（$133〜149。実働分のみ課金・Arm・160 GB の前提）だけで、Azure Spot（$259〜292）を含む他の時間課金型は下端が $200 超で超過。固定費型はホスト固定料金（CPX42×1〜2 で $80〜160。利用時間に依存せず、7 lane 分の disk も足さない）で、容量（CPX42 は 320 GB でプール約 348 GiB 未満が既知、CCX33 は disk 未確認）と収容数が未検証のため条件次第。**利用量が伸びる傾向にあることが、固定費型を第 1 候補（条件付き）に置く理由**だが、その収容性は未検証。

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
| 参考 | lane 作成から最終活動まで（上限なし） | 167.45（14 日 224.99） | 約 5,024（利用小計だけで CAX31 約 $194、Azure Spot 約 $380、他の試算候補は $200 超。§1.2） |

### 4.3 計算式・前提

- 月額 = **VM 時/月 × 時間単価**（8 vCPU/16 GB 相当を各 lane に確保する**仮定**。実際の lane はビルド時以外ほぼアイドルなので、サイズを小さくできる候補では下がる）。
- 時間単価は §2 の値。秒課金・最低課金（Cloud Run 最低 1 分、CodeBuild 分切上げ、Hetzner 時間課金）の丸めは**含めない**。
- ディスク・snapshot・転送・IP・無料枠・基本料金は別（§4.5）。表の時間単価が disk を含む候補（Daytona・Blaxel・Namespace・Northflank・Sprites・Fly volume 按分など）は §2 の注記どおり。
- 為替は **1 EUR = 1.15 USD（仮定）**。

### 4.4 候補ごとの月額（**利用小計**、USD。全候補の正本）

この表は利用小計（VM 時/月 × 時間単価のみ）。最終列は各セルの上下端から機械的に導いた「全幅が $200 以下のシナリオ」（△ = 範囲が $200 をまたぐ）で、**保持費を足した予算判定は§4.4.1**。判定規則は§1.2。

| 候補（時間単価） | A | B | C | D | E | 全幅 $200 以下のシナリオ |
|---|---:|---:|---:|---:|---:|---|
| **Hetzner CAX31 時間課金**（€0.0336→$0.0386。実働分のみ課金には削除・再作成と状態復元が要る、Arm、160 GB） | 35–40 | 64–73 | 2 | 42–77 | 133–149 | A〜E 全て |
| **Azure F8s v2 Spot**（$0.0757） | 68–78 | 127–143 | 5 | 82–152 | 259–292 | A, B, C, D |
| **Hetzner CPX42 時間課金**（€0.1114。実働分のみ課金には削除・再作成が要る） | €100–115（≈ $115–132） | €187–211（≈ $215–243） | €7 | €121–224（≈ $139–258） | €381–430 | A, C（D △） |
| **GCE c3-standard-8 Spot** Iowa（$0.1428） | 129–147 | 240–270 | 9 | 155–287 | 488–551 | A, C（D △） |
| DigitalOcean Basic（$0.14286、CPU 共有。月上限 $96/台） | 129–147 | 240–270 | 9 | 155–287 | 489–551 | A, C（D △） |
| **EC2 c7i.2xlarge Spot**（$0.1497） | 135–154 | 251–283 | 10 | 163–300 | 512–577 | A, C（D △） |
| EC2 c7g.2xlarge Spot（$0.1749、Arm） | 157–180 | 294–331 | 11 | 190–351 | 598–674 | A, C（D △） |
| OVHcloud c3-16（$0.2154、storage 別） | 194–222 | 362–407 | 14 | 234–432 | 737–831 | C（A △） |
| Hetzner CCX33 時間課金（€0.2219） | €200–229（≈ $230–263） | €373–419 | €14 | €241–445 | €759–856 | C |
| Koyeb Standard 2xlarge（$0.2304、16 vCPU/16 GB/160 GB。適合性も未検証） | 207–237 | 387–435 | 15 | 250–462 | 788–888 | C |
| **Northflank**（約 $0.2746、暫定価格。BYOC・無料資源 $20/月は未反映） | 247–283 | 461–519 | 18 | 298–551 | 939–1,059 | C |
| EC2 c7g.2xlarge OD（$0.29） | 261–299 | 487–548 | 19 | 315–582 | 992–1,118 | C |
| **Fargate ARM 8/16**（公式 $0.316） | 284–325 | 531–597 | 20 | 343–634 | 1,081–1,218 | C |
| Azure F8s v2 OD（$0.338） | 304–348 | 568–639 | 22 | 367–678 | 1,156–1,303 | C |
| EC2 c7i.2xlarge OD（$0.357） | 321–368 | 600–675 | 23 | 388–716 | 1,221–1,377 | C |
| Fly performance-8x（$0.3667） | 330–378 | 616–693 | 23 | 398–736 | 1,254–1,414 | C |
| **Fargate x86 8/16**（公式 $0.395） | 356–407 | 664–747 | 25 | 429–793 | 1,351–1,523 | C |
| Morph（約 $0.40、標準単価。Scale $250/月・7,500 MCU 込みなら A で約 $250〜290［推測］。スペック保証なし） | 360–412 | 672–756 | 26 | 434–803 | 1,368–1,542 | C |
| GCE c3-standard-8 OD Iowa（$0.4032） | 363–415 | 677–762 | 26 | 438–809 | 1,379–1,555 | C |
| Namespace Devbox（**$0.4937**、Linux M 掲載 $0.48/時 + 永続 50 GB、boost 8） | 444–509 | 829–933 | 32 | 536–991 | 1,688–1,904 | C |
| └ Namespace 仮定案（$0.004/分 = $0.24/時 を Linux M に適用した場合、**$0.2537**、確認できない仮定） | 228–261 | 426–479 | 16 | 275–509 | 868–978 | C |
| Lambda MicroVMs 4/8（$0.5045） | 454–520 | 848–954 | 32 | 548–1,013 | 1,725–1,945 | C |
| CodeSandbox（約 $0.60） | 540–618 | 1,008–1,134 | 38 | 652–1,204 | 2,052–2,314 | C |
| GCP Cloud Run Jobs 8/16（$0.6336） | 570–653 | 1,064–1,198 | 41 | 688–1,272 | 2,167–2,443 | C |
| E2B（$0.6624。構成の提供も未確認、別途 **Pro $150/月**） | 596–682 | 1,113–1,252 | 42 | 719–1,329 | 2,265–2,554 | C |
| Daytona（$0.6673） | 601–687 | 1,121–1,261 | 43 | 725–1,339 | 2,282–2,573 | C |
| Blaxel（$0.6706） | 604–691 | 1,127–1,267 | 43 | 728–1,346 | 2,293–2,586 | C |
| Sprites（8CPU+16GB+50GB hot を常時使用と仮定 $0.692。上限値、§4.6） | 623–713 | 1,163–1,308 | 44 | 752–1,389 | 2,367–2,669 | C |
| Modal（$0.952、disk・snapshot 別） | 857–981 | 1,599–1,799 | 61 | 1,034–1,911 | 3,256–3,671 | C |
| Lambda MicroVMs 8/16（$1.0089） | 908–1,039 | 1,695–1,907 | 65 | 1,096–2,025 | 3,450–3,890 | C |
| CodeBuild Large（$1.20） | 1,080–1,236 | 2,016–2,268 | 77 | 1,303–2,408 | 4,104–4,627 | C |
| **Vercel Sandbox**（CPU 全使用 $1.3632、暫定。CPU は active 時のみ課金で、RAM 割当だけでも $0.339/時 → A $305–349） | 1,227–1,404 | 2,290–2,576 | 87 | 1,480–2,736 | 4,662–5,257 | C |
| Depot（$1.44、+$20/月プラン） | 1,296–1,483 | 2,419–2,722 | 92 | 1,564–2,890 | 4,925–5,553 | C |

目標サイズ未達のため試算に入れない: Cloudflare（標準最大 4/12/20 GB。上位構成は未確認）、AgentCore Code Interpreter（2/8/10 GB。$0.255/時）、E2B Hobby。Runloop は除外。Nitro Sandboxes は追加料金なしで、費用は下層 EC2 に従う。

（Hetzner の USD は €×1.15 の仮定。他は表の時間単価 × VM 時/月。端数は四捨五入。C は観測 Cargo 時間そのままの参考ケース。）

#### C の感度（利用小計が $200 に達する請求時間。「観測時間のまま」は参考ケースで、上下のどちらとも言えない）

請求時間が観測（64 VM 時/月）の何倍になると利用小計が月 $200 に達するか（`200 ÷ 時間単価`。同期・起動・cache 復元・分単位切上げ・待機の時間は未測定なので倍率として示す）。

| 候補（時間単価） | $200 に達する請求時間/月 | 観測 64 時間の何倍か |
|---|---:|---:|
| Fargate ARM（$0.316） | 約 633 時間 | 約 9.9 倍 |
| Fargate x86（$0.395） | 約 506 時間 | 約 7.9 倍 |
| Cloud Run Jobs（$0.6336） | 約 316 時間 | 約 4.9 倍 |
| CodeBuild Large（$1.20、分単位切上げ） | 約 167 時間 | 約 2.6 倍 |
| Vercel（CPU 全使用 $1.3632） | 約 147 時間 | 約 2.3 倍 |
| Depot（$1.44） | 約 139 時間 | 約 2.2 倍 |

CodeBuild/Vercel/Depot は観測時間の約 2.2〜2.6 倍で $200 に達するため、分単位の丸め・再ビルド・パイプライン化で容易に超え得る。Fargate や Cloud Run Jobs は余裕があるが、cache 復元を含めた実測がないと結論は出せない。

### 4.4.1 推奨構成の予算判定（正本。利用小計 + 算入できた保持費、月額 USD）

**保持方式（Spot VM を lane 停止中も保持する場合）**。いずれも「その容量でビルドできる」測定値ではない。
- **全プール保持（比較仮定）**: 各 lane が約 348 GiB（≈ 374 GB）のプールを disk に保持。`7 lane × 374 GB × $0.08/GB 月` ≈ **$209/月**（EBS gp3、材料の $8/100 GB 月。AWS の課金単位が GiB なら 348 GiB で約 $195）。
- **縮小キャッシュ保持**（§5.2 の C「作業集合だけの golden snapshot」から各 lane に復元）: **100 GB/lane**（7×100×$0.08 = **$56**）。**50 GB/lane は感度例**（$28）。縮小後に必要な容量は推測で未実測。
- 7 lane は平均同時存在数（§4.5。過大評価の可能性）。**保持量は A と D で同じ 7 lane に固定**した比較（D で lane 数が増える影響は見ていない）。丸め前に加算した。
- **未算入**: snapshot からの復元費（読み出し・snapshot 保管料。材料に単価なし）、通信・NAT・IPv4（EBS 側は $3.65/個·月）、Spot 中断の復旧・再実行。
- **目安**: EC2 c7i Spot の A で $200 に収めるには、保持費の余地が $200 − $135〜154 = 約 $46〜65 → **1 lane あたり約 82〜116 GB 以下**。
- **Azure/GCE は disk 単価が材料になく未確認**。EBS 同額で置いた数値は仮定上の参考値で、実額の判定根拠にしない。

| 構成 | 保持方式 | A 合計（利用小計 + 保持費） | D 合計（同） | 判定（A／D） | 未算入・前提 |
|---|---|---:|---:|---|---|
| **EC2 c7i Spot** | 全プール保持（374 GB × 7） | 135–154 + 209 = **$344–364** | 163–300 + 209 = **$372–510** | 超過／超過 | 下端が $200 超で、復元費が未算入でも確定 |
| EC2 c7i Spot | 縮小 100 GB × 7 | 135–154 + 56 = **$191–210** | 163–300 + 56 = **$219–356** | 条件次第／超過 | A は上端が $200 超かつ復元費・縮小容量でのビルド可否が未確認。D は下端 $219 が $200 超 |
| EC2 c7i Spot（感度例） | 縮小 50 GB × 7 | 135–154 + 28 = **$163–182** | 163–300 + 28 = **$191–328** | 条件次第／条件次第 | A は上端が $200 以下でも復元費・容量が未確認。D は $200 をまたぐ |
| Azure F8s v2 Spot（disk 単価未確認、EBS 同額の参考値） | 全プール | 68–78 + 209 = $278–287 | 82–152 + 209 = $292–361 | 条件次第／条件次第 | 仮定上は下端が $200 超だが実額の根拠にしない |
| Azure F8s v2 Spot（同上） | 縮小 100 GB | $124–134 | $138–208 | 条件次第／条件次第 | disk 単価・復元費未確認 |
| Azure F8s v2 Spot（同上） | 縮小 50 GB | $96–106 | $110–180 | 条件次第／条件次第 | 同上 |
| GCE c3-standard-8 Spot Iowa（PD 単価未確認、EBS 同額の参考値） | 全プール | 129–147 + 209 = $338–357 | 155–287 + 209 = $365–496 | 条件次第／条件次第 | 仮定上は下端が $200 超だが実額の根拠にしない |
| GCE c3 Spot（同上） | 縮小 100 GB | $185–203 | $211–343 | 条件次第／条件次第 | PD 単価・復元費未確認 |
| GCE c3 Spot（同上） | 縮小 50 GB | $157–175 | $183–315 | 条件次第／条件次第 | 同上 |
| Hetzner CAX31 時間課金（Arm、160 GB） | (i) 停止時に削除し再作成 | 利用小計 $35–40 + 復元費（未確認） | $42–77 + 復元費（未確認） | 条件次第／条件次第 | 削除・復元の実装、snapshot/volume 単価未確認。160 GB でプールは載らず縮小必須、Arm 未検証 |
| Hetzner CAX31 時間課金 | (ii) サーバ保持（存在中は課金） | 7 台 × 月上限 €20.99 ≈ **$169**（月上限を適用した場合。利用時間に依存しない。上限を適用しない時間課金の合計は lane 存続中ずっと起動の $194） | 同左 | 条件次第／条件次第 | 上端 $200 以下だが 160 GB・IPv4・転送が未確認 |
| Hetzner CPX42 時間課金（320 GB） | (i) 停止時に削除し再作成 | 利用小計 $115–132 + 復元費（未確認） | $139–258 + 復元費（未確認） | 条件次第／条件次第 | 削除・復元の実装・単価未確認。320 GB は 348 GiB 未満 |
| Hetzner CPX42 時間課金 | (ii) サーバ保持 | 7 台 × €69.49 ≈ **$559** | 同左 | 超過／超過 | 下端が $200 超 |
| Koyeb Standard | — | $207–237 | $250–462 | 超過／超過 | 利用小計の下端が $200 超 |
| **固定費型 CPX42×1／×2／CCX33×1** | サーバのローカル disk（保持費を別に足さない） | ホスト固定 **$80／$160／$159**（利用時間に依存せず、7 lane 分の disk を足さない） | 同左 | 条件次第／条件次第 | CPX42 は 320 GB でプール 348 GiB 未満が既知（縮小または追加 volume が要る）、CCX33 は disk 未確認。追加 volume 単価・IPv4・転送・収容数・同時ビルド制御は未検証 |

結論（ケース別）: **超過** = EC2 c7i Spot の全プール保持（A, D）と縮小 100 GB の D、Hetzner CPX42 のサーバ保持、Koyeb。**条件次第** = 上記以外の推奨構成（EC2 c7i の縮小 100 GB の A と縮小 50 GB、Azure/GCE の全ケース、Hetzner の削除・再作成とサーバ保持（CAX31）、固定費型）。**無条件に「収まる」構成はない**。条件を解消するには「縮小プールで実際にビルドできる容量の実測」「復元費・disk/volume/snapshot 単価の確認」「削除・再作成と状態復元の実装」「収容数の実測」が必要。

### 4.5 ストレージ・snapshot・転送・基本料金（入れられる範囲）

- **lane の平均同時存在数**（停止中のディスク保持量の目安）: 167.45 VM 時/日 ÷ 24 = **約 7.0 lane**（close 時刻でなく最終活動までなので過大評価の可能性）。
- **EC2 EBS gp3**: 100 GB = $8.00/月（東京 $9.60）。7 lane × 100 GB を保持するなら 7×$8 = **約 $56/月**（50 GB なら約 $28。これは**縮小キャッシュ保持**の仮定で、全プール（374 GB × 7 lane）なら約 $209/月。§4.4.1）。snapshot 単価は材料に無く未確認。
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

**固定費型の方針（条件付き）**: ホスト固定料金（$80〜160。利用時間に依存せず、7 lane 分の disk は足さない）は、利用が E（直近 5 日の水準）まで伸びた場合の Spot の利用小計（$259〜577。Azure/GCE/c7i）を下回る。ただし**この比較は容量（プール縮小または追加 disk）と収容数・同時ビルド制御が満たされることが前提で、いずれも未検証**。

---

## 5. ローカル同期に必要なもの

### 5.1 Nix dev shell（flake・LIBCLANG/CEF・cargo fork）

- ビルド環境は Nix dev shell が前提（`docs/dev/development.md`）。`flake.nix` は `turtton/cargo` を `v0.103.0-9-turtton.5` に pin し（`flake.nix:22–23`）、既定 dev shell は fork、`upstream-cargo` shell は upstream Cargo + sccache を使う。fork は `turtton.5` 以上が必要（共有 pool の GC 競合修正）。`LIBCLANG_PATH`、`CEF_PATH`、`LD_LIBRARY_PATH` は dev shell が設定する（sandbox は継承しないので `sandbox-build` skill 経由で明示）。
- `sandbox-build` wrapper は `nix print-dev-env --offline` から環境を復元し、必要に応じ process-guard bundle を用意する（`.agents/skills/sandbox-build/SKILL.md`）。**VM には少なくとも、対応する Nix store/flake inputs、Rust・native build 依存、対象に応じた libclang・CEF・ランタイムライブラリ、guard bundle が要る。オフライン使用には入力の事前配置が必要。**
- クラウド側の選択肢: (a) **flake.lock を固定した VM image/snapshot に Nix store を焼き込む**（lane 起動 = snapshot 復元）、(b) 起動時に `nix develop` を実行して substituter から取得（初回は遅い）、(c) 自前 binary cache を置く（Cachix 等。**費用・認証は未調査**）。CEF 配布物は別途取得（`scripts/setup-cef.sh`）。
- **Nix を正式にサポートする製品は統合報告でも確認できなかった**（汎用 VM に Nix を入れられることと製品サポートは別。devcontainer は DevPod と Coder で公式確認）。**VM 型（固定費型・Spot）は Nix 導入の自由度が高い。microVM SaaS はカスタム image の可否を要確認。**
- アーキテクチャ: Arm（Lambda MicroVMs、CAX、Graviton、Fargate ARM）を使う場合は Nix 全体と CEF が aarch64 で動くか未検証。

### 5.2 cargo の共有ビルドプール（約 348 GiB）

実測の前提: `~/.cargo/targets` は約 **348 GiB**（evorch-a24028d2 が **303 GiB**、shared-deps **36 GiB**。`du` は前任 worker による）。これは**過去の全 worktree/コミットの累積**で、1 つの commit のビルドに必要な作業集合はこれより大幅に小さい（**推測**。実測が必要）。

fork は `CARGO_TARGET_DIR` を無視し、`${CARGO_HOME:-~/.cargo}/targets/<workspace>-<hash>/` に中間成果物、`shared-deps/` に依存を置き、内容キーで worktree 間共有する。共有 pool の全利用者は `turtton.5` 以降が必要で、並行ビルド中の無指定 `cargo clean` は避ける。新 worktree でも (1) コンパイル時パス env を使うユニット、(2) mtime フォールバックのファイルは再ビルドされる。upstream shell は checkout ごとの `target/` と `RUSTC_WRAPPER=sccache` を使い、複数 checkout で単一 `CARGO_TARGET_DIR` を共有しない（`docs/dev/development.md`）。

| 選択肢 | 概要 | 長所 | 短所 |
|---|---|---|---|
| **A. サーバ常駐プール（固定費型）** | 専有/大 VM のローカル NVMe にプールを持ち、全 lane が read-write で共有 | 一番単純、cold start なし | サーバ 1 台に依存、並行 GC の整合（`turtton.5` 以上）。**現行価格の候補は disk が 348 GiB 未満（§4.7）なので、縮小プールか追加 volume が前提** |
| **B. プール snapshot から復元** | EBS/PD snapshot（lazy load）、または SaaS snapshot に焼く | lane 起動が均一 | 348 GiB の lazy 復元は初回遅い（**未測定**）。snapshot 保管料。古い GC 対象の肥大 |
| **C. 作業集合だけを golden snapshot に** | main の最新 commit 1 つ分のビルドを済ませた image を定期更新 | 小さく速い。差分だけ再ビルド | 更新ジョブの運用。mtime/パス env で再ビルドされる分は残る |
| **D. sccache + remote cache（S3/GCS 等）** | `upstream-cargo` shell が前提 | 追加サーバ不要 | **fork の shell は sccache を使わない**。**sccache は workspace crate・proc-macro・build script をキャッシュしない**（`docs/dev/development.md`）＝大型 workspace で効きにくい。cache 10 GiB 既定 |
| **E. ビルド結果のみ持ち出す（binary artifact）** | CI 型：ビルド・テストをリモート専用 runner（CodeBuild / Cloud Run Jobs / Fargate）で行い、結果だけ戻す | プール不要 | lane の対話性が下がる。cache の置き場を別に設計する必要（C シナリオ） |
| **F. 外部 FS（EFS/S3 Files）上に target** | Lambda MicroVMs の 32 GB 制限回避 | 容量を稼げる | **小ファイル・rename・ロックでの性能が未検証**。cargo の incremental との相性が不明 |

**推奨（暫定）**: 固定費型は A、従量型は C（定期更新の golden snapshot）＋ B。F は実測してから。プールの定期トリミング（fork の GC）も併用。

### 5.3 git worktree と未 push/未コミット変更の転送

**現行の worktree の位置づけ**: ADR 0031 で旧 runtime 管理 worktree は廃止され、作成場所・時期・掃除はエージェントと skill（`worktree-pr`）の責務（`.worktrees/` は配置例。並列 Worker を分けることも runtime の強制ではない）（`docs/adr/0031-remove-isolated-workspaces.md:27–35,56–58`）。lane brief の `workspace`（`branch`/`worktree`/`notes`）は**宣言**であり、場所の予約・排他・権限拡大をしない（`crates/event-bus/src/lane.rs:203–232`、`crates/runtime/src/meta/lanes.rs:487`）。lane の保存レコードは lane 自身の `thread_id`、作成元の `origin_thread_id`、任意の `lead_thread_id` を持ち、thread と lane は同一識別子ではない（`crates/storage/src/lanes.rs:81–89`）。**lane close は run 停止・thread/worktree 削除・lane detach を行わない**（`crates/runtime/src/lane_close.rs:1–7`）。→ リモート VM の停止・削除は lane close と別に設計しないと**停止忘れ課金**になる。GUI は thread の `active_root`（ローカルパス）をそのまま開く（`crates/gui/src/core_client/local/context.rs:60-100`。ローカルに無い worktree は欠落扱い）。**リモート実行ではこのパス前提が崩れる。**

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
| **3** | **thread/run 実行境界（core ごとリモート）** | `crates/workbench-client/src/transport.rs:38`（`trait Transport`、実装は `UnixTransport` のみ）、`crates/core-launcher/src/lib.rs`（**ローカル cold start 専用**）、`crates/evorch-core/src/main.rs`（core）、`crates/runtime/src/lanes.rs`（`recover_lanes_on_startup`、`resume_stopped_lane`）、`crates/workbench-host/src/lane.rs:1–21`、`crates/storage/src/lanes.rs:81–89`、`docs/dev/single-core-integration.md`（単一 core 前提の移行記録 ADR 0045。GUI/CLI は Unix socket 経由で core に接続し、「Threat model: remote control」節（L50）に Web/Tailscale 経由の制御の脅威モデルがある。**全体は未精読**） | 新しい `Transport`（SSH 転送/WebSocket）とリモート launcher を足し、lane の run を**リモート core** で動かす。runtime 側を VM に置くので thread binding、lane 通知・状態、provider 認証も境界をまたぐ | provider 呼び出しも FS もシェルも同じ場所、境界が最も素直 | **履歴 DB（SQLite）と資格情報がリモートにできる**（推論の代理ができない）。lead/Orchestrator との lane 間通信（`lane_lead`、mailbox 等）が core をまたぐ。単一 core 前提の設計と衝突する可能性。pre-v1 方針により互換層は不要だが、既存 lane の再開を壊さないこと（AGENTS.md の Compatibility policy） |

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
14. **実測の範囲**: 追加で測りたいもの（起動時間、ピーク時の超過 VM 時、アイドル時の実使用 CPU/RAM、観測時間の欠損補完、外部 FS 上の Cargo）。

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
- リポジトリ内: `docs/dev/development.md`（cargo fork・プール・sccache・CEF）、`docs/dev/single-core-integration.md`、`flake.nix`、`.agents/skills/sandbox-build/SKILL.md`、`docs/adr/0031-remove-isolated-workspaces.md`、`0021-bwrap-linux-sandbox.md`、`0008-threat-model-phased-adoption.md`、`crates/sandbox/src/{exec,bwrap,credential,egress,inference,boundary,cpu_budget}.rs`、`crates/tools/src/{tool,executor,post_edit}.rs`、`crates/tools/src/tools/{shell,shell/guidance,edit,grep/search,git_diff}.rs`、`crates/runtime/src/{runtime,network,agent_loop,lanes,lane_close,meta/lanes}.rs`、`crates/storage/src/lanes.rs`、`crates/event-bus/src/lane.rs`、`crates/config/src/types/provider.rs`、`crates/routing/src/factory.rs`、`crates/workbench-client/src/transport.rs`、`crates/workbench-host/src/lane.rs`、`crates/core-launcher/src/lib.rs`、`crates/gui/src/core_client/local/context.rs`。

---

## 10. ユーザー回答後の絞り込み・PoC・最小設計（追記）

### 10.1 Ready 向け要約

- **候補は Fly.io Sprites の 1 つに絞る。** マネージドで自前運用を避けられ、実使用 CPU/RAM 課金と停止中 compute 無課金、永続 filesystem、egress allow-list の情報が今回の条件に最も近い。最大 8 CPU/16 GB・100 GB は仕様値で、実性能・初期 quota・通常 sleep 後のプロセス復旧は未検証。
- **月額は仮定依存。** シナリオ A（900〜1,030 lane 時/月）の平均 0.6 CPU・1.5 GB/lane なら compute 約 **$50〜58/月**、2 CPU・4 GB/lane なら **$148〜169/月**。cache 30〜50 GB/Sprite、同時存在7 lane、30日間ずっとhotの保存例は **$103〜172/月**、coldなら **$4〜7/月**。computeと合わせた総額は前者でも$100超、後者は$200超になり得る。$100/$200に収まるとは現時点で判定できない。
- **PoC見積もり（仮定付き）:** 最大実使用単価$0.658/時でcold build 3×1h=$1.97、warm build 5×0.5h=$1.65、逐次10 lane-hour=$6.58、1 Spriteのcache 100 GBを7日hot=$11.47、準備・停止確認8h=$5.27、egress/ログ/税/誤差予備費$20、合計 **約$46.94（上限$50内）**。10 lane-hourは逐次試験で、10環境を7日保持する想定ではない。想定外料金は予備費内でなければ即停止する。
- **PoCは予算上限$50（実支出上限）**。$40で警告、$50到達または超過予測で強制停止・新規起動禁止。見積もりはprovider capを保証しないため、課金監視・即時停止手段を事前確認する。確実なcapがなく、手動監視リスクをユーザーが明示許可しない場合は開始しない。計測は別途ユーザー許可後に実施する。
- **ユーザーが別途許可すること:** Fly.io アカウント登録、Fly.io認証と試用後に必要な支払方法登録、Sprites作成・実行、ソース/ログの外部送信、egress先の許可。Fly認証はユーザーが保持し、GitHub tokenは片方向snapshotのPoCでは不要（後続で同期するなら最小権限・短命 token を別途検討）。試用条件・課金cap・quotaは登録前に確認する。
- **残る論点:** laneごとのcache容量・tier、7 lane以上の累積環境費、close後7日保持と削除、雛形Sprite/checkpoint複製によるlane間cache再利用可否・費用、CPU/RAM実測、quota、sleep/wake、egress強制性。ローカルagent loopのままではホスト停止中にlaneが進まないため、ホスト非依存要件との折合いも残る。

### 10.2 候補選定と月額試算

親判断の第一候補 Sprites を採用し、第二候補は置かない。Hetzner CAX31 は低価格だが、lane ごとの作成・削除、状態・cache 退避、Arm 互換確認、停止では課金が止まらない運用を要し、「最初から自前運用を避ける」「登録数を少なく」の優先に反する。Daytona は管理型で egress allow-list が魅力だが、価格・$200 credit/カード不要条件とも検索結果越しの情報が残り、追加登録の費用・試用条件を確定できないため今回は候補に加えない。

Sprites の算式（公式原文・公式検索結果を含む添付調査値。今回確認分は 2026-12-04 UTC、前回メモ由来は同日取得。出典性質は §10.6 参照。現行価格は申込前に再確認）:

| シナリオ A の平均実使用仮定（laneあたり） | CPU/RAM compute | 予算との比較（保存・通信等を除く） |
|---|---:|---|
| 0.6 CPU、1.5 GB RAM、900〜1,030 時 | (0.6×$0.0385 + 1.5×$0.021875)×時間 = **$50〜58** | $100 未満。ただし合計額は保持費等未算入 |
| 2 CPU、4 GB RAM、900〜1,030 時 | (2×$0.0385 + 4×$0.021875)×時間 = **$148〜169** | $200 未満の範囲だが、保持費等で $200 を超える可能性 |
| 8 CPU、16 GB RAM を常時実使用 | (8×$0.0385 + 16×$0.021875)×時間 = **$592〜678** | $100/$200 とも超過する上限例。割当可能サイズの料金ではない |

保存費試算（仮定: 1 Sprite/lane、cache 30〜50 GB/Sprite、30日=720時間、§4.5の同時存在約7 lane）:

| 7 lane分 | 30日hot | 30日cold | 1 Sprite月額 |
|---|---:|---:|---:|
| 30 GB × 7 | $103.27 | $4.08 | hot $14.75 / cold $0.58 |
| 50 GB × 7 | $172.12 | $6.80 | hot $24.59 / cold $0.97 |

単価はhot $0.000683/GB時、cold $0.000027/GB時。close後はpatchのローカル取り込み確認まで保持し、確認後にremote環境を削除する。仮運用として未取り込み環境は7日で警告し、ユーザー確認後に削除（未確認なら自動削除しない）。§4.5の活動日平均9.39 lane作成なら7日で約66環境が残り得る。30〜50 GBをcoldで置く単純例は **約$38〜64/月**、hotなら **約$974〜1,623/月**。未処理patchが積み上がれば費用も累積する。実際のtier移行やpatch取り込み期間は未確認。

MVPのcache再利用は同一laneの永続Sprite内のみ。雛形Sprite/checkpointから他laneへ複製できるか、複製時の容量・課金・整合性は未確認で、再利用費は未算入。新laneは原則cold buildとなる。単一Spriteの100 GB全量hotは$49.18/月、coldは$1.94/月。egress、税、ログ、backup等は未確認。旧§1.1/§4.6は平均0.8 CPU・4 GB等の異なる前提。本節のCPU平均はlaneあたりで、同時活動数に応じて総使用量は増える。

**登録・課金要件:** 添付調査は新規アカウントの $1・7日試用、カード不要とSprites単価を公式原文（2026-12-04確認）とする。egress allow-list・checkpoint詳細は公式検索結果越し。試用後の支払方法、PAYG初期quota、予算cap機能、停止 API の課金条件は未確認。登録・カード登録・作成は別途許可前に行わない。

**却下（今回の絞り込み）:** Hetzner CAX31 — 安価だが削除・退避運用と Arm 確認が必要。Daytona — 管理型だが今回の試用・価格条件は検索結果越しで、候補登録を増やす。Codespaces — 2-coreでも900〜1,030時間で$162〜185にstorage別、egress制限にも不適合懸念。E2B — Hobbyは1時間寿命/10同時/最大8 GiBで条件不足、Proは$150基本料。Blaxel — 16 GB例だけで compute 約$596〜682。Morph — 構成・停止・snapshot費用が未確認で推薦根拠不足。Lambda MicroVMs — 8/16常時は約$908〜1,039、32 GB disk・実行上限の前回メモ上の制約。以上は今回の選定から外したもので、非対応との断定ではない。

### 10.3 PoC 計測計画（実行は別途許可後）

1. **開始ゲート・内訳見積もり:** ユーザーが登録・支払方法・送付対象・外部送信に同意する。最大実使用単価$0.658/時で cold build 3×1h=$1.97、warm build 5×0.5h=$1.65、逐次10 lane-hour=$6.58、1 Spriteのcache 100 GBを7日hot=$11.47、準備・停止確認8h=$5.27、egress/ログ/税/誤差予備費=$20、計 **$46.94**。10 lane-hourは逐次計測で、10環境の同時保持ではない。税・実課金・試用適用は未確認で、$20の予備費に収まる保証はない。計画上限$50、$40警告、$50到達/超過予測で停止する。provider capまたは課金監視・即時停止の手段を事前確認し、確認不能なら手動監視リスクをユーザーが明示許可しない限り実施しない。
2. 同一 commit・同一 Rust toolchain/lockfile・同等 resource 上でローカル基準値と cloud 値を記録。evorch 相当の workspace について **cold build、cache warm 後の build**、CPU/RAM 実使用、disk 使用量を測る。初回起動と cache あり再開、snapshot 送付（圧縮前後サイズ・転送時間）、sleep 後の起動/再開・プロセス消失と作業状態復旧、1 lane から段階的に同時数を増やしたときの遅延・失敗・合計費用を測る。
3. egress は許可先（必要 provider/registry）の疎通を確認し、未許可 domain の拒否と迂回可否を安全な検証先で確かめる。公開インターネット全面遮断と等価だと仮定せず、実際の強制機構を記録する。稼働時間、CPU秒、RAM GB時、storage tier/GB時、egress、税・請求明細を独立記録し、概算式と請求を突合する。
4. **中止手段・認証:** 各試行前後に停止状態を確認し、予算閾値・不明な料金で停止。停止不能なら管理画面/APIから削除して請求とresource一覧を確認する。アカウント作成、Fly.io認証/token、支払方法登録はユーザーが行い、Fly認証情報をworkerへ渡さない。片方向snapshotのためGitHub tokenは不要（将来同期する場合はpush不可・短命・repo限定を優先）。LLM provider credentialはremoteに置かずlocal proxyとする。

### 10.4 evorch 最小設計案

原則として lane を実行環境の単位にする。agent loop・会話履歴・provider credential はローカル core に残し、lane の shell とファイル操作を同じ遠隔 workspace に向ける。shell のみ遠隔化する #1 はビルド専用案であり、ユーザーが求める lane 全体移動ではファイル系ツールと場所が食い違うため MVP として採用しない。独自 provider 抽象やリモート core は過剰なので後続に回す。

| 段階 | 最小内容・根拠 |
|---|---|
| **MVP: lane 属性と環境 lifecycle** | 保存 lane record に `execution_target: local \| remote` と provider/environment ID を置く案。設定の置き場所は `crates/storage/src/lanes.rs:81–89` の `LaneRecord` が識別・再開に適し、`LaneBrief.workspace`（`crates/event-bus/src/lane.rs:203–232`）は宣言情報なので実行先を置かない。workspace 共通既定値は `crates/config/src/types/sandbox.rs:24–42` に置く余地がある。実際に local/cloud を lane ごとに選択する UI/設定は新設が必要。 |
| **MVP: tool dispatch** | `Tool` trait `crates/tools/src/tool.rs:98`、`ToolExecutor` の cwd・workspace/file boundary `crates/tools/src/executor.rs:145–188,239–260` を境界に、既存ツール catalog/schema/order を変えず remote executor へ dispatch。shell だけの `SandboxFactory` (`crates/runtime/src/runtime.rs:360`, `crates/runtime/src/network.rs:70–95`) では全ファイル操作を移せない。agent loop はローカル (`crates/runtime/src/agent_loop.rs:839`) に維持し provider 認証を VM に置かない。 |
| **MVP: snapshot / patch** | ローカルから片方向 snapshot。起点はlaneに結び付いたbranchのHEAD commit（実装時にworktreeがない現行前提を解消する方法は要設計）。既定は追跡済みコミット内容のみ。未コミット/untracked/ignoredは送らない。追跡ファイル同期は明示opt-in。結果patchをローカルで確認・適用し、署名付きcommitはローカル取り込み時に再署名。適用候補 `crates/apply-patch/src/apply.rs:127`、`crates/tools/src/patch_fs.rs:78–248`、差分取得 `crates/tools/src/tools/git_diff.rs:107`。 |
| **MVP: close・費用・時間** | close両経路後の共通通知 `crates/runtime/src/lane_close.rs:197` がhook候補。remote stopを要求し、pendingを記録・再試行する。close済みlaneへのremote dispatchは拒否（現行closeはrun停止しない）。patch取り込み確認まで環境を保持し、その後削除。idle/最大連続稼働時間でも停止。費用cap警告と超過時の続行/強制停止は `ask_user` 相当で確認し、返答なし・失敗時は停止。費用API未確認のため、usage請求情報が得られない場合は確保CPU/RAM×時間とstorageから保守的に推定。run budget `crates/config/src/types/budget.rs:8–38` は金額capでない。reminderも停止保証でない。 |
| **MVP: egress/同意** | 現行の既定denyと許可先方針をremote側で強制し、remote shellも審査付き `network` の考え方を保つ。`NetworkPolicy` `crates/sandbox/src/network.rs:1–32` はOS強制ではない。`EgressPolicy` `crates/sandbox/src/egress.rs:1–7,34–64` はVMにそのまま適用できない。`unsandboxed` はローカルのみ。機能有効化時にソース・ログ送信への同意を得る。 |
| **後続** | オプションの追跡ファイル継続同期、同時数・自動 quota 管理、provider 抽象、複数 provider、UI で月 cap 超過時の「続行/強制停止」選択、リモート core/GUI。`Transport` は現状 `crates/workbench-client/src/transport.rs:38` で Unix 実装のみ。これらを MVP に先取りしない。 |

**close の失敗経路:** 両経路が通る `announce_lane_closed` (`crates/runtime/src/lane_close.rs:197`) をhook候補とする。stop pendingを保存しstartup recovery `crates/runtime/src/lanes.rs:358` および明示retryから再実行する。closeをstop成功まで無限にblockしない。Provider stopの冪等性と課金継続時の警告を定義する。

### 10.5 言語別キャッシュ preset

348 GiB のローカル共有プールを遠隔 lane に複製する前提を撤回し、evorch 固有パスを含まない名前付き「言語別 cache preset」を定義する。preset は初回ビルド後に保持する対象、容量上限、再利用条件、破棄方針を宣言し、project/language 単位で使えるものとする。MVP は Rust のみ、後に Node（package cache）、Python（wheel/download cache）、Go（module cache）等を追加できる型・設定にする。

Rust preset の初期候補は Cargo registry と git source cache、および選択的 `target` である。evorch では fork Cargo が `${CARGO_HOME:-~/.cargo}/targets/` と `shared-deps/` を使い、upstream shell は checkout ごとの `target/` と sccache を使う（`docs/dev/development.md:10–11,26–27,41–45`）。したがって汎用 preset は環境変数・toolchain・lockfile を cache key に含め、fork 固有 `targets/` を標準にしない。容量を超えたら古い成果物を GC し、巨大な `target` 全体を同期しない。

保持先候補は各lane Spriteの永続disk（100 GB内）。仮定cache 30〜50 GB/Spriteなら1 Sprite月額hot $14.75〜24.59、cold $0.58〜0.97。§10.2の7環境例は全hot $103〜172/月、cold $4〜7/月。close後7日で約66環境が積み上がる活動率ではcold約$38〜64/月、全hot約$974〜1,623/月の感度例となる。patch取り込み確認後削除とするが、確認遅延で累積する。MVPでの再利用は同一lane Sprite内のみ。雛形Sprite/checkpoint複製の可否・容量費・課金は未確認で、複製可能になるまでは新laneはcold build。Rust cache実容量、圧縮率、object storage費用は未測定。言語横断cache serviceはMVPに作らない。

### 10.6 追記の出典・既存記載との整合

この追記で再利用した候補値は添付 web_researcher 報告の区別を保持する。今回確認分の取得日は **2026-12-04（UTC）**。Sprites の CPU/RAM・storage料金・新規試用条件は報告上「公式原文」、egress allow-list/checkpoint詳細は「公式検索結果越し」、Hetzner の一部storage/価格と Daytona の料金・試用条件は「検索結果越し」、E2B料金は「公式原文」、Blaxel/Morph等の一部は「前回メモ」としている。価格は現行保証ではなく契約前に再確認する。コード根拠は添付 explorer 報告の file:line を再掲したもので、実装済み機能を意味しない。

本追記は §1 の旧結論「固定費 Hetzner」「Spot VM」「SaaS 複数案」および §7 の旧段階案を削除しない。これらは前回の調査・議論時点の案として残し、**ユーザー回答後の今回の判断は §10 を優先**する。旧 §5.3 の「未コミット差分を含める暫定推奨」と §6.2 の「選択式 branch/PR 等」は、今回回答の既定（コミット済み追跡ファイルのみ、patch でローカル適用）により上書きされる。今回の目的は lane 全体の cloud 化であり、ビルドだけを送る §6.3 #1 は PoC の主対象ではない。

## 11. Sprites PoC 実測結果と推奨

実施 2026-12-04（UTC）、commit `e4a7163d`、Sprite 3 つ（最大同時 2、すべて削除済み）。生データ・手順・コマンドは PoC 作業ディレクトリの `results.md`（repo 外。必要なら本節へ転記）。以下の数値は **upstream cargo 1.99.0・CI 準拠の環境変数・support テストグループ**（CEF/Chromium/Nix 系は対象外）での実測で、ローカルは混雑したホスト（load 33〜87）上の値。

**4 CPU 列の位置づけ**: Sprite は 8 vCPU 固定で 4 vCPU 構成は選べない。「Sprite 4 CPU」は、承認済みの代替として **同じ 8 vCPU の Sprite 上で `taskset -c 0-3` + `cargo -j4`（テスト並列 4）に制限した測定**であり、専用 4 vCPU 構成の実測ではない（メモリ・ストレージは 8 vCPU 時と同じ。ローカルの 4 コア列も 24 thread ホスト上の `taskset -c 0-3`）。

### 11.1 実測値

| 項目 | Sprite 8 CPU | Sprite 4 CPU 相当（8 vCPU 上の taskset + -j4） | ローカル 24 thread / taskset 4 | GitHub CI（4 vCPU） |
|---|---|---|---|---|
| cold build A（`evorch`+`evorch-js-worker`） | 108〜219 s、CPU 389〜434 s | 120 s（再実行 276 s）、CPU 385〜413 s | 116 s / 118 s、CPU 300 / 261 s | – |
| cold build B（support テストバイナリ全部） | **3,132〜4,354 s**、CPU 2,232〜2,693 s | **801 s**（再実行 2,793 s）、CPU 1,962〜2,177 s | 346 s / 432 s、CPU 1,335 / 1,093 s | `tests (support 1/1)` 735〜1,166 s（cache 復元あり） |
| 差分 build B（葉 issue-report / 中核 event-bus） | 2,791 s / 4,298 s | 472 s / 643 s | 61 s / 135 s、71 s / 163 s | – |
| support 全テスト（4,397 件） | 約 400 s（CPU 約 1,600 s）、**失敗あり**（cache 1 件、remaining は workbench-host で 10 件超） | 約 650 s（CPU 約 1,500 s）、**cache・remaining とも rc=100 で失敗**（失敗件数は未取得） | 約 106 s / 約 295 s、全 pass | 同ジョブ内 |
| メモリ（cgroup avg / peak） | 2.4〜4.9 / 4.2〜6.8 GB | 2.1〜7.0 / 4.5〜8.2 GB | 未計測 | – |
| disk | `target/` 28.9 GB（cold 後）〜32.4 GB（テスト後）、cargo-home 1.3 GB、clone 0.14 GB（lane 1 つ約 34 GB） | 同左 | 32.3 GB | – |

- **CPU 秒は Sprite がローカルより約 1.6〜1.9 倍多く、wall はさらに数倍〜十数倍遅くばらつく**。cold A+B の CPU は Sprite 8 CPU が 2,621〜3,127 s・4 CPU 相当が 2,347〜2,591 s、ローカルが 1,635 s（24 thread）・1,354 s（taskset 4）。support テストの remaining も 1,454〜1,595 s 対 919〜1,041 s で約 1.5 倍。ただし**測定方法とリンカが違う**（Sprite = cgroup `cpu.stat` の usage で kernel の I/O 処理等を含み sys が 270〜780 s と大きい。ローカル = `time` の user+sys、gcc+mold。Sprite = clang+mold）ため、純粋な計算量の差とは言えない。
- B の最中は `io.pressure full` 60〜90%、`MemTotal` 16 GB のうち約 8〜9 GB が guest から見えず実効 RAM が約 7〜8 GB、page cache 不足で rlib を nbd 経由に再読込していた。8 並列は 4 並列相当より速くならなかった（-j8 で B 3,100〜4,350 s、-j4 相当で 801〜2,793 s）。再現性が低く、最速値（801 s）は例外。
- sleep: idle が長いほど最初の exec が遅い（hot 1.5 s → 15 分 3.7 s、17 分 6.1 s、約 45 分 18.0 s）。**プロセス・ファイルは保持**。ただし **バックグラウンドプロセスは Sprite を起こし続けない**（hold 無しは 28 分で CPU 77 s）。Tasks API（`/.sprite/api.sock`）で hold と heartbeat が必須。ストレージ(nbd)再マウントで実行中ジョブが 1 回強制終了、flyctl の websocket 切断が 2 回。
- checkpoint: 作成 1.5 s（2 GB）/ 4.0 s（32 GB）、復元 6.4 s（2 GB）/ **87 s**（32 GB。復元後は lazy 読み込みで最初の build が +2.5 分）。一覧・info に**サイズ表示なし**（課金サイズは不明）。復元でプロセスは消える。
- cache 保持 30 日（34 GB/Sprite）: hot $16.7、cold $0.66（7 lane で hot $117、cold $4.6）。
- egress: 既定は無制限（`rules: []`）。policy は DNS 許可/拒否のみで**監査ログなし**。Sprite 内の `tcpdump`（DNS + TCP SYN、約 3,300 行/時）で通信先は取得でき、**crates.io（index/static）、static.rust-lang.org、github.com / release-assets.githubusercontent.com、get.nexte.st、archive.ubuntu.com** を確認。**models.dev**（既定イメージ内のツールが 80 回解決。こちらは起動していない）も観測。tcpdump は lane 内から停止・改ざん可能で、**観測対象は DNS と TCP SYN のみ。非 TCP や DNS を使わない通信、キャプチャ外の経路は網羅しない**。
- 認証: `flyctl sprites ...`（v0.5.26）は flyctl のホストログインでそのまま動いた。`sprite` CLI は別 token（sprites.dev）が必要で、`fly tokens create` の token は 401。課金は `flyctl billing`（`usage --by sprite`、`alert set`）で取得可、反映は数時間遅れ。**金額の hard cap は無く、alert（メールのみ）まで**（$40 を設定済み）。

### 11.2 実費

PoC 全体の請求（`fly billing`、全 Sprite 削除直後）: **usage $1.24（CPU $0.27 / RAM $0.94 / hot storage $0.03）、credit $1.00 使用、due $0.24**（反映遅延で若干増え得る）。内訳は cgroup の CPU 秒・`memory.current`（page cache 込み）× wall から出した試算（CPU $0.23 + RAM $0.72 + storage 少額）と整合。Starter Credit は消費済みで実請求 $0.24 が発生。予算上限（$50 が実支出上限、$40 が警告）に対し 5% 未満。Fly.io 側に自動停止はなく、$40 は alert（メール通知のみ）で、停止は lane 側の見積もりと手動の destroy に依る。

### 11.3 月額試算（使用量ベース、§10.2 の前提を実測で置換）

**算入範囲**: CPU 秒・RAM GB-h・storage GB-月の PAYG 単価（CPU $0.0385/CPU-h、RAM $0.021875/GB-h、hot $0.000683/GB-h、cold $0.000027/GB-h）。**未算入**: egress（現時点で非計量とされるが将来不明）、税、checkpoint の保持（課金サイズ不明）、warm 待機・起動の端数、Sprite 作成/復元に要する時間の課金、cold からの復元で増える wall。

前提: 900〜1,030 lane 時/月、同時 7 lane、Cargo 時間は 2〜7%（18〜72 h）、lane あたり 34 GB（support グループ分のみ。全 workspace は未測定で増える）。S1 = ビルド/テストのみ Sprite（agent loop はローカル）、S2 = lane 時間中ずっと Sprite active（常時消費 0.15 CPU・1.0 GB は**未実測の仮定**）。**CPU 時間は「ローカルの Cargo 時間 × 平均 3 コア」という仮定**で、実測の Sprite/ローカル比 1.6〜1.9 を build 分に掛けると、S1 高・S2 高の build CPU は 216 CPU-h → 約 346〜410 CPU-h（月約 $5〜7.5 増）になる。**変わるのは予算の区分（$100 / $200 との大小）ではなく金額の端数**だが、S2 高は常時分 約 154 h と合わせて約 500〜565 CPU-h となり、Adventurer の CPU 枠 450 h を超え得る（超過 約 50〜115 h ＝ $2〜4.4）。以下の表は、この補正を入れない値。

| | 月使用量 | PAYG compute |
|---|---|---:|
| S1 低 / 高 | CPU 54 / 216 h、RAM 160 / 1,300 GB-h | $5.6 / $36.8 |
| S2 低 / 高 | CPU 190 / 370 h、RAM 1,060 / 2,330 GB-h | $30.5 / $65.2 |

storage は保持条件で分かれる（7 環境 × 34 GB = 238 GB-月。cold $0.0194/GB-月、hot $0.492/GB-月）:

| 保持条件 | storage | S1 低〜高 合計 | S2 低〜高 合計 |
|---|---:|---:|---:|
| 7 環境・全期間 cold | $4.6 | **$10〜41** | **$35〜70** |
| 7 環境・全期間 hot | $117 | $123〜154 | $148〜182 |
| §10.2 の close 後 7 日保持（約 66 環境 × 34 GB = 2,244 GB-月）・全 cold | $43.6 | $49〜80 | $74〜109（S2 高 約 $109） |
| 同・全 hot | 約 $1,103 | 約 $1,109 以上 | 約 $1,134 以上 |

**判定（条件付き）**: 算入範囲（上記）に限り、**7 環境を全期間 cold で保持できるなら $100・$200 に収まる**。全期間 hot では S1 で $100 超、S2 高で $200 近傍（$182）。66 環境を cold 保持すると S2 高は約 $109 で $100 を超える（$200 内）。66 環境を hot にすると $200 を大きく超える。**したがって判定は storage の tier と保持環境数に依存する**。重要な未確認: **hot から cold への移行条件・課金開始タイミングは確認できていない**（上記 87 s は checkpoint の**復元**時間であって tier 移行ではない。cold 保持の費用は「cold 単価が適用される」前提の試算）。

**サブスクリプションプランとの比較（加入操作はしていない）**: 公式 changelog の Adventurer $20（CPU 450 h / RAM 1,800 GB-h / storage 50 GB-月 / 同時 20）、Veteran $50（800 h / 3,200 GB-h / 100 GB-月 / 50）、Hero $100（1,200 h / 4,800 GB-h / 150 GB-月 / 100）。月額は含有量付きの基本料で、超過は標準単価で上乗せ、cap にならず繰り越しは不明。下は同じ使用量での「基本料 + 超過」。

| compute 使用量 | PAYG | Adventurer（基本 $20 + 超過） | Veteran（基本 $50 + 超過） | Hero（基本 $100 + 超過） |
|---|---:|---:|---:|---:|
| S1 低（54 h / 160 GB-h） | $5.6 | $20.00 + $0 = $20.00 | $50.00 | $100.00 |
| S1 高（216 / 1,300） | $36.8 | $20.00 + $0 = $20.00 | $50.00 | $100.00 |
| S2 低（190 / 1,060） | $30.5 | $20.00 + $0 = $20.00 | $50.00 | $100.00 |
| S2 高（370 / 2,330） | $65.2 | $20.00 + **RAM 超過 $11.59**（530 GB-h）= $31.59 | $50.00 | $100.00 |

storage（238 GB-月、枠は Adventurer 50 / Veteran 100 / Hero 150 GB-月）を**枠が同じ tier で差し引かれると仮定した場合**の超過分: cold は PAYG $4.6 に対し Adventurer $3.7 / Veteran $2.7 / Hero $1.7、hot は PAYG $117 に対し Adventurer $92.5 / Veteran $67.9 / Hero $43.3。**storage 枠が hot/cold どちらで評価されるか、checkpoint を含むかは未確認**。総額（compute + storage。Adventurer/Veteran/Hero は上記の storage 枠仮定を含む）:

| 総額（7 環境） | PAYG | Adventurer | Veteran | Hero |
|---|---:|---:|---:|---:|
| S1 低・cold | $10 | $23.7 | $52.7 | $101.7 |
| S1 高・cold | $41 | $23.7 | $52.7 | $101.7 |
| S2 低・cold | $35 | $23.7 | $52.7 | $101.7 |
| S2 高・cold | $70 | $35.2 | $52.7 | $101.7 |
| S1 低・hot | $123 | $112.5 | $117.9 | $143.3 |
| S2 高・hot | $182 | $124.0 | $117.9 | $143.3 |

**現行の新規加入可否は未確認**（sprites.dev/pricing には Free/PAYG/Enterprise のみで、changelog の数値との整合は未検証）。**以下の順位は、上の 7 環境の総額表の 6 行から直接読み取れる範囲に限る**（66 環境や、表にない hot の行へは一般化しない）:
- **cold**: S1 低だけは PAYG が最安（$10 対 Adventurer $23.7）。S1 高・S2 低・S2 高では Adventurer が最安（それぞれ PAYG 比 $17.7・$11.5・$34.6 安い）。
- **hot**（**storage 枠が同じ tier で差し引かれるという未確認の仮定の下で**）: S1 低は Adventurer が最安（$112.5。PAYG $123、Veteran $117.9）、S2 高は Veteran が最安（$117.9。Adventurer $124.0、Hero $143.3、PAYG $182）。
- **Hero はどの行でも最安にならない**。
- CPU 1.6〜1.9 倍の補正（上記）を入れても、この 6 行の順位は変わらない（PAYG は +$2〜7.5、S2 高の Adventurer は CPU 超過 $2〜4.4 が加わるのみ。S2 高・hot では Veteran との差が $6.1 から $8〜10.6 に広がる）。

**PAYG で開始する理由は、どれかが「安い」ことではなく、判断に必要な次の 3 点が未確認なこと**: (1) 現行プランに新規加入できるか、(2) storage 枠がどの tier（hot/cold）に適用されるか、(3) 実際の使用量（CPU-h、RAM GB-h、storage GB-月と tier、保持環境数）。加入は金額 cap にならず、枠が余る月は基本料が無駄になる。**ただし表の範囲で PAYG を選ぶと、最安の選択より割高になり得る**（S2 高で、cold は Adventurer 比で約 $35/月、hot は Veteran 比で約 $64/月。S1 高・cold でも約 $18/月）。逆に、枠が余るのに加入した場合の損は S1 低・cold で約 $13/月（Adventurer $23.7 対 PAYG $10.2）。

**切り替えの手順**: (a) 加入できるかと storage 枠の適用 tier を確認する。(b) 実際の使用量（`fly billing usage --by sprite`）から、**PAYG の継続を含む全候補（Adventurer / Veteran / Hero）の月額総額（基本料 + 超過 + storage）を計算して比べ、最小のものを選ぶ**。請求総額が $20 を超えたかどうかは判断基準にしない。

### 11.4 推奨

- **evorch の build/test を載せる主要な実行環境としては、現時点では推奨しない（保留）**。費用は問題ない（PoC 全体で約 $1〜2、月額は保持条件次第で $10〜180 超）が、cold build の wall が 13〜73 分でばらつき（CI の `tests (support 1/1)` は cache 復元込みで 12〜19 分、cache-save の cold 級でも最大 31 分）、実効 RAM 不足による I/O 律速、再マウントによるジョブ強制終了、テスト失敗（未調査）、Tasks hold 必須という運用上の落とし穴がある。
- 使う場合の条件: 並列度は 4 以下、`target` の cache は cold 保持、重い job は detached + Tasks hold + 結果ファイル回収（exec セッション依存にしない）、checkpoint は定期的に作り復元時間（32 GB で 87 s）を織り込む。cache の lane 間再利用（雛形 checkpoint の複製）と cold tier 移行条件は未検証。

### 11.5 §10.4 最小設計案への修正点

1. **tool dispatch / 実行**: 長時間コマンドは flyctl/API の exec セッションに依存させず、Sprite 内で detached 起動 + Tasks API hold（5 分 expiry、60 s heartbeat、終了時 DELETE）+ 結果ファイル回収にする。接続断・再マウント後は lane 復旧で再実行できる設計にする。
2. **egress（§10.4 の「現行の既定 deny を remote 側で強制」を修正）**: **制限はかけず（`rules: []`）通信先を記録する方針**に変更。記録は Sprite 内の常駐 `tcpdump`（DNS + TCP SYN）を lane 開始時に起動し、lane close 時にホストへ回収して通信先一覧にする。Sprites の policy は DNS allow/deny のみで監査ログが無く、tcpdump は lane 内から停止・改ざんできるため、**改ざん耐性のある監査ではなく、非 TCP や DNS なしの通信も網羅しない**ことを明記する。既定イメージの models.dev 等、lane が起動していない通信先も出る。
3. **close・費用**: §10.4 の「費用 API 未確認」を更新。`flyctl billing usage --by sprite` / `billing alert set` が使える（反映は数時間遅れ、alert はメールのみで停止しない）。停止は lane 側の destroy/idle 管理で担保し、PAYG に金額 cap が無い前提で `ask_user` による継続確認を残す。
4. **cache（§10.5）**: lane あたり実測 34 GB（support 群のみ）。hot 常時保持は 7 lane で $117/月、close 後 7 日保持（約 66 環境）を cold 保持しても約 $44/月なので、**idle の lane の cold 化と削除ポリシー（cold tier への移行条件・課金の確認を含む）を前提**にし、`target` 全体の保持か registry のみの保持かは再評価する。checkpoint は作成が秒単位だが、一覧にサイズが出ず課金サイズは不明。
5. **snapshot**: 測定できたのは「**公開済みの固定 SHA（`e4a7163d`）を Sprite 内で匿名 https clone して取得できた（5 s）**」ことだけ。§10.4 の片方向 snapshot（lane に結び付く**未 push の branch HEAD** を起点とする）を置き換えるものではなく、未 push の HEAD は clone では届かないため、その経路は引き続き別途設計が必要。認証は flyctl のホストログイン（`flyctl sprites`）。`sprite` CLI は別 token が必要なので採用しない。
6. **未検証**: テスト失敗（8 CPU・4 CPU 相当とも）の原因、cache の lane 間複製、全 workspace の cache 容量、実効 RAM が変動する原因（balloon 疑い）、1 時間超 idle 後の復帰、cold tier 移行条件と storage 枠の評価 tier、現行の新規加入可否。

## 12. k8s（案 (ii)）S0 前提確認の結果

> **Status (2026-12-26): paused.** The k8s / cluster-lane path (case (ii), S0–S2a, #1763) is paused by user decision. The local homelab k8s cluster cannot currently handle Rust builds: the earlier attempt in #1737 pressured node memory and I/O and affected Longhorn (see 12.7). The PoC resources are being removed: namespace `evorch` on the shared homelab cluster (there was no evorch-dedicated cluster, only a namespace), Flux-managed from `turtton/infra` `clusters/main/apps/evorch/`. S2b (work-tree transfer) is not started and is paused. The cloud direction moves to the Sprites 2 PoC.

実施 2026-12-10 UTC、evorch main `d148a9c345e24d10ae508d9dd7341ec34ad6618f`（nix で `evorch-core` と `claude-agent-sdk-bridge` をビルド。bridge 0.3.329、bwrap 0.11.2）、cluster `admin@homelab`、node **toliworker-3**（計画の toliworker-1 から変更。理由は §12.3 冒頭と 12.5）。生データは repo 外（`$S0/out`）に置き、ここへ要約した後に削除した。cluster に作ったものは `evorch-s0`（Namespace、ResourceQuota、Pod、PVC `s0-longhorn` 30Gi と、それに応じて自動作成された PV と Longhorn volume）だけで、実行後にすべて削除した（確認結果は 12.5）。

### 12.1 環境

| 項目 | 値 | 取得方法 |
|---|---|---|
| Talos / k8s / kernel / containerd | Talos v1.12.1 / v1.35.0（kubelet・apiserver）/ 6.18.2-talos / containerd 2.1.6 | `.status.nodeInfo` |
| user.max_user_namespaces（host） | **0**（G1。Talos 既定の KSPP のまま） | s0-v0 の `/proc/sys/user/max_user_namespaces` |
| kubelet featureGates / seccompDefault / userNamespaces | `featureGates` は `LocalStorageCapacityIsolationFSQuotaMonitoring=true` のみ明示。**`seccompDefault=true`**。`userNamespaces` は configz に出ない（null） | `/api/v1/nodes/<n>/proxy/configz` |
| yama.ptrace_scope / SELinux | ptrace_scope=**2**。Pod 内から `/sys/fs/selinux/enforce` は読めない（ファイル無し）。emptyDir の XFS mount には `seclabel` が付く。**enforce の状態は未判定**（U5） | E-* 行（s0-v0） |
| Pod 内の状態（v0） | uid=1000、`uid_map= 0 0 4294967295`（user namespace 無し）、`CapEff=0`、`NoNewPrivs=1`、`Seccomp: 2`（filter 1 個）。`/proc` のマスク: `/proc/bus /fs /irq /sys /sysrq-trigger /acpi /interrupts /keys /timer_list /scsi` | E-* 行（s0-v0） |
| Longhorn SC | `longhorn`（既定）: replicas **2**、dataLocality **disabled**、fsType **ext4**、reclaimPolicy **Delete**、`volumeBindingMode: Immediate`、dataEngine v1。Longhorn の disk は node の EPHEMERAL とは別（419 GiB 級）。replica は worker-1 と toliworker-1 に置かれ、Pod は toliworker-3（locality 無し） | `kubectl get sc longhorn -o yaml`、`nodes.longhorn.io`、`replicas.longhorn.io` |
| emptyDir の実体 | `/dev/sda5` の XFS（`prjquota`）。node の nodefs = imagefs = 60 GB | bench の `findmnt` |
| admission | MutatingWebhook: cnpg・kube-prometheus-stack・longhorn。ValidatingWebhook: 同 3 つ。**Pod・PVC・Namespace を対象にするものは無い**（cnpg は postgresql.cnpg.io、prometheus は monitoring.coreos.com、longhorn は longhorn.io と storageclasses）。Kyverno・Gatekeeper の CRD と Deployment は無く、ValidatingAdmissionPolicy も無い（MutatingAdmissionPolicy は resource type 自体が無い）。apiserver は `--admission-control-config-file`（PodSecurity の既定）と `--enable-admission-plugins=NodeRestriction` | `kubectl get *webhookconfigurations`、`get crd`、apiserver の起動引数 |

**Flux との関係（読み取りだけで確認）**
- Flux v2.10.1。Kustomization は 12 個（すべて `flux-system` 名前空間。source は `ssh://git@github.com/turtton/infra`、`Lepinoid/infra`、`YukkuriLaboratory/infra`）、HelmRelease は 24 個。`flux` CLI は host に無いため、`kubectl get kustomizations,helmreleases -A -o yaml` で確認した。
- **どれも `evorch-s0` を対象にしない。** Kustomization/HelmRelease の YAML 全体を grep した `evorch` の一致は 0 件。`spec.targetNamespace` を持つのは `lepinoid-workloads`（lepinoid）・`yukulab-workloads`（yukulab）・HelmRelease `livekit`（fluxer）だけ。`status.inventory` に `evorch` を含む項目も 0 件。つまり `evorch-s0` は Git（turtton/infra）で管理されていない。
- Flux の prune は、Kustomization の `status.inventory` に載った object（Flux が apply し `kustomize.toolkit.fluxcd.io/name|namespace` ラベルを付けたもの）だけが対象になる。これは Flux の仕様（私の既存知識。今回は公式ドキュメントを取得していない）と、上の inventory 実測を合わせた判断。`evorch-s0` はそのラベルを持たなかった（作成直後の `kubectl get ns --show-labels` は `app.kubernetes.io/part-of`、`kubernetes.io/metadata.name`、PSA の 2 つだけ）。manifest にも `kustomize.toolkit.fluxcd.io/*` は含めていない。実行中に Flux が `evorch-s0` を変更・削除した形跡は無い。
- 付随の観察: 別の namespace `openclaw`（Flux `apps` 管理）が Terminating のまま存在していた。今回の作業とは無関係で、触っていない。

### 12.2 securityContext と bwrap（T1–T7）

**G1=0 のため、計画の分岐どおり項目 1 は確認だけで止めた**（v1〜v4 の Pod は作っていない）。

| V | hostUsers | seccomp | procMount | 起動 | baseline 警告（server dry-run） | T0 | T1 | T2 | T2n | T3 | T4 | T5 | T6 | T7 | 失敗理由（要約） |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| v0 | true | RuntimeDefault | Default | 起動 | なし | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | **PASS** | `bwrap: No permissions to create a new namespace`、T0 も `unshare: Operation not permitted`（max_user_namespaces=0） |
| v1〜v4 | — | — | — | 未実施 | v1: seccomp Unconfined で警告。v2: なし。v3: seccomp Unconfined で警告。**v4: なし** | — | — | — | — | — | — | — | — | — | G1=0 の分岐で省略 |
| v5 | false | Unconfined | Unmasked | **起動しない**（`ContainerCreating` のまま 60 秒） | seccomp Unconfined で警告（procMount の警告は無し） | — | — | — | — | — | — | — | — | — | `FailedCreatePodSandBox ... failed to start noop process for unshare: fork/exec /proc/self/exe: no space left on device`（5 回再試行） |

- `kubectl label --dry-run=server --overwrite ns evorch-s0 pod-security.kubernetes.io/enforce=baseline`（v5 が存在する間）の警告は `s0-v5: seccompProfile` だけ。
- 判定（I-2〜I-5）: **W = 無し（I-2 を満たす構成を確認できていない）**。**分類 = C**（G1=0。infra PR を出してから Phase 2 だけやり直す）。分類 A・B・D は判定できていない。
- v5 の `no space left on device` は、`hostUsers:false` で kubelet が user namespace を作ろうとして `max_user_namespaces=0` に当たった形（ENOSPC は user namespace 数の上限超過の errno）。これは、1.35 の kubelet/containerd がこの Pod で実際に user namespace を要求したことを示す（`UserNamespacesSupport` が使われている）。ただし上限が 0 なので、idmap mount や procMount Unmasked の可否は確認できていない。
- **T7（process-guard の smoke）は RuntimeDefault・uid 1000・Capability 無し・user namespace 無しの Pod で PASS した。** guard（pidfd、subreaper、`/proc/self/fd` の exec）は yama ptrace_scope=2 でも動く（U6 の見込みどおり）。bwrap を使わない部分は、この制約下でも載る見込み。
- S0-B（idmap と製品試験）と S0-C（Pod 内の core 待機時 RSS）は、W が無いため実施していない。

### 12.3 I/O と cargo build（-j8、8 CPU / 12Gi）

**縮小した条件（計画からの逸脱。ユーザー承認済み）**: G0（空き ephemeral 75Gi 以上）を満たす toliworker が無かった。allocatable は 3 台とも約 50Gi で、kubelet 実測の空きは toliworker-1 が約 10 GiB、-2 が約 12 GiB、-3 が約 26 GiB だった（mainworker-1 は空き約 357 GiB だが CPU の空きが約 3.9 で 8 CPU が入らない）。そのため **toliworker-3 で、次の縮小版を実施**した（測定中は 1 分ごとに nodefs の空きと DiskPressure を監視。空き 11.5 GB 未満か DiskPressure で自動中断する設定。実際は最低でも約 16.6 GB の空きがあり、DiskPressure=False のまま完了）。
- emptyDir の `sizeLimit` 12Gi、ephemeral-storage は request 14Gi / limit 16Gi（計画は 32Gi / 40Gi と 30Gi）。CPU 8、memory 12Gi は計画どおり。
- ビルド対象は `-p evorch-core --bin evorch-core` の dev profile だけ（計画は `evorch` と `evorch-js-worker`。`CARGO_PROFILE_DEV_DEBUG=0`、clang+mold）。target が 8 GiB を超えたら cargo を止める監視付き（作動せず。完了時 target は 7.8 GiB、cargo-home は 1.1 GiB）。
- fio の file 量を縮小（seq は 2 GiB、randrw は 512 MiB × 4 job）。
- 測定は **emptyDir を先に、Longhorn を後に順番に**行い、片方が済むたびに src・target・cargo-home を削除した（計画の交互実行はディスク制約のためやめた。U9 のとおり、順序と時間帯の影響は分離できていない。toliworker-3 は他のテナントと共有）。
- cold build A は各 2 回。ローカルの参考値（L-1）は取っていない。§11.1 の 116 s（24 thread、別の対象）とは対象が違うので比べられない。
- 不具合の記録: 最初の実行で build の監視 loop が `set -e` と `pipefail` の組み合わせで落ち、emptyDir の cold build rep1 の mem 値が取れずスクリプトが止まった。監視の不具合を直して build 以降を再開した。最初の実行の emptyDir cold A（wall 320.02 s、user 1207.48 s、sys 195.09 s）は再実行値（下表）と同程度。表は再実行後の値。

| 指標 | emptyDir（XFS） | Longhorn（ext4、replicas 2） | 比 L/E | ローカル参考 |
|---|---|---|---|---|
| fio seq write / read MiB/s | 450 / 931 | 73 / 196 | 0.16 / 0.21 | 未測定 |
| fio 4k randrw IOPS r/w、clat p99 ms | 65,341 / 28,035、3.72 / 2.18 | 3,502 / 1,506、92.80 / 104.33 | 0.05 / 0.05、約 25 / 48 倍 | 未測定 |
| fdatasync p50 / p99 ms（4 KiB 書き込み） | 0.17 / 1.52 | 5.08 / 13.43 | 約 29 / 8.9 倍 | 未測定 |
| 小ファイル 作成 / stat / 削除 s（22,100 件） | 3.13 / 0.22 / 0.98 | 7.18 / 0.24 / 0.88 | 2.3 / 1.1 / 0.9 | 未測定 |
| cold A wall s（rep1 / rep2）、user+sys s | 320.16 / 318.82、1,394 / 1,397 | 343.28 / 356.88、1,399 / 1,428 | **1.07 / 1.12** | §11.1: 116 s（対象が異なる） |
| no-op wall s（rep1 / rep2） | 1.33 / 2.43 | 12.57 / 7.39 | 9.5 / 3.0 | 未測定 |
| incr（`event-bus` を touch）wall s（rep1 / rep2） | 36.07 / 34.60 | 62.60 / 63.07 | **1.74 / 1.82** | 未測定 |
| mem_peak / anon_peak MiB、io_full %（cold A rep1） | 8,667 / 5,062、0 % | 9,939 / 5,171、3 % | — | — |
| mem_peak / anon_peak MiB、io_full %（cold A rep2） | 8,628 / 5,234、0 % | 8,913 / 5,223、3 % | — | — |
| target / cargo-home GiB | 7.8 / 1.1 | 7.8 / 1.1 | 1.0 | — |
| 初回の fetch + cargo fetch s | 21.0 | 16.6 | — | — |

- `mem_peak` は page cache を含む cgroup の `memory.current` の最大値、`anon_peak` は anon のみ。`memory.events` の oom と oom_kill は 0、Pod の再起動 0、evict 無し。

**判定（B-1〜B-5）**
- **B-1 Longhorn が実用: 不成立。** 4 条件のうち、cold A の比は 1.07 / 1.12（1.3 以下で可）と io_full 3%（20% 以下で可）は満たすが、**incr の比 1.74 / 1.82（1.5 以下を超える）と no-op の wall 12.57 s / 7.39 s（5 s 以下を超える）を満たさない。**
- **B-2 条件付き: 該当。** incr の比が 1.3〜2.0 の範囲。**`target/` を emptyDir に置き、src、cargo-home、DB を Longhorn に置く構成**を推奨する（cold build はほぼ同等なので、効くのは incremental と no-op の小ファイル I/O）。ただし emptyDir は node の EPHEMERAL（上のとおり toliworker は空きが 10〜26 GiB）で、target が 7.8 GiB になる。
- **B-3 不可: 該当しない。** 比は 2.0 以下で、FAILED・OOM・evict は無し。
- **B-4 DB の置き場: 要注意。** fdatasync の p99 が **13.43 ms**（10〜50 ms の範囲）。p50 は 5.08 ms。SQLite を PVC に置く場合は、同期の頻度を下げる設計（WAL、まとめ書き）が前提。fio の 4 KiB 書き込みであり、SQLite そのものの測定ではない。
- **B-5 参考値**: 12Gi の中で `-j8` の cold build は完走した（anon_peak 約 5.2 GiB、page cache を含む mem_peak は最大 9.9 GiB、OOM 無し）。8 CPU の cgroup quota（`cpu.max 800000 100000`）で cold A は約 319 s（`-p evorch-core` のみ。§11.1 と対象が違う）。

### 12.4 RSS / CPU（ローカル、2026-12-10 14:26:36〜15:26:38 UTC の 60 分、10 秒間隔）

計画は 2 時間だったが、短縮して 60 分とした（ユーザーの許可内。最低 30 分）。標本化は `/proc` の読み取りだけで、1 回の走査に約 3〜4 秒かかり、実際の標本間隔は約 14 秒（各区分 262 標本）。

**動いていた lane の数**: **正確な数は取れていない。** 実行した worker の sandbox からは、他の lane のプロセスの environ（TMPDIR）が読めず（Permission denied）、`/var/tmp/evo-*` にも自分の lane しか見えなかった。代わりに 1 分ごとの近似値を記録した（58 標本）。生きているコマンドラインに現れた `.worktrees/<名前>` の種類は **3〜8（平均 5.6）**、guard が起動した子（`evorch-guard-*`）は **5〜19**、SDK の bridge（`bridge.mjs`）は最大 **1**（`sdk_sessions` が 1 以上だった標本は 8 個だけ）。lane の定義が worktree と一致する保証は無いので、正確な値が要るなら evorch 側の状態から取り直す。

| 区分 | 標本数 | proc 最大 | RSS p50/p95/max MiB | Anon p50/max MiB | CPU% p50/p95/max |
|---|---|---|---|---|---|
| core | 262 | 2 | 1,085 / 1,560 / 1,664 | 1,035 / 1,609 | 130.4 / 224.1 / 255.4 |
| sdk（bridge の node + bwrap 等） | 8 | 4 | 327 / 353 / 353 | 179 / 184 | 0.0 / 0.0 / 0.0 |
| guard | 262 | 12 | 25 / 30 / 34 | 2 / 4 | 0.0 / 0.0 / 0.0 |
| js-worker | 0 | — | 観測なし（この期間は `evorch-js-worker` が動いていなかった） | — | — |
| tool（core の子孫。sdk 以外） | 262 | 78 | 3,261 / 8,199 / 10,856 | 2,151 / 8,107 | 79.3 / 250.1 / 450.6 |
| （参考）gui（Pod には載らない） | 262 | 13 | 185 / 1,049 / 1,152 | 157 / 432 | 5.7 / 95.1 / 106.0 |

- tool 区分には、この S0 の作業自体（nix のビルド、約 0.5 GB の payload の tar+gzip、kubectl）と他の lane の cargo ビルドが入っている。値が大きいのは主にビルドで、S1 の lane の見積もりに使うときは「ビルドを含む重い lane」の値として読む。
- sampler の guard の判定を、`/proc/self/fd/N --launch ... evorch-guard-*` で動く実際の guard に合わせて直した（計画の付録 C は `evorch-process-guard` という名前だけを見ていた）。
- **Pod 内の core 待機時（S0-C）**: W が無いので未実施。

**目安の式の結果**: Pod の memory ≒ core の p95 + k × (1 session あたりの SDK の p95) + js-worker + tool の余裕 1 Gi。ここで core p95 = 1,560 MiB、SDK の p95 = 353 MiB（`sdk_sessions`=1 の標本 8 個だけ。信頼度は低い）、js-worker = 観測なしのため 0 とした。
- 4Gi の Pod（4,096 MiB）: (4,096 − 1,560 − 1,024) ÷ 353 ≒ 4.3 → **軽い lane は k = 4**。
- 8Gi の Pod（8,192 MiB）: (8,192 − 1,560 − 1,024) ÷ 353 ≒ 15.9 → **k = 15**。
- この式は tool の余裕を 1 Gi としているので、ビルドを含む lane には当てはまらない。§12.3 のとおり、`-j8` の cold build だけで anon が約 5.2 GiB になる（js-worker も未観測）。

### 12.5 S1 への入力と infra PR 項目

**結論**: bwrap（sandbox と SDK 境界）が Pod の中で動くかは、**host の `user.max_user_namespaces` が 0 のため判定できなかった（分類 C）**。S1 の前に infra PR を出し、Phase 2（v0〜v5 の比較）をやり直す必要がある。bwrap の 4 系統（§0 の計画の整理）のうち、新しい `/proc` を mount するもの（pid namespace を分ける shell、MinimalSandbox、SDK 推論境界）は、`user.max_user_namespaces` を上げた後でも、RuntimeDefault と `procMount: Default` だけでは失敗する見込みが残る（未確認。計画の scratch での疑似再現の結果）。

**infra PR（turtton/infra。S0 では実行していない）に必要な項目**
1. **Talos の `machine.sysctls` に `user.max_user_namespaces`**（Talos v1.12 の KSPP 既定は 0。計画の 6-1 によれば v1.12 は `machine.sysctls`、v1.14 以降は `SysctlConfig`。例の値は 11255）。evorch の Pod を置く node にだけ適用する方針を infra で決める。
2. その後に S0 の Phase 2 だけをやり直す（G1>0 の分岐。v0〜v5 の T0〜T7 と、`hostUsers:false` の Pod での idmap mount の確認 B1・B2）。
3. **evorch 用 namespace の PodSecurity**: この cluster の server dry-run では、`hostUsers:false` + `procMount: Unmasked`（v4）は `baseline:latest` で警告が出なかった（計画は、1.35 の alpha gate が既定無効のため警告が出ると想定していた。apiserver の feature gate の状態は確認していない）。一方 seccomp `Unconfined` は警告・拒否される。既存の privileged namespace（`monitoring`、`longhorn-system`、`tailscale`）の例にならって S1 の namespace を privileged にするか、`machine.seccompProfiles` の Localhost profile を使うかを、v1〜v5 をやり直した結果で決める。
4. **ephemeral storage**: toliworker-1/2/3 の nodefs は 60 GB で、実際の空きが 10〜26 GiB しかない。target（約 8 GiB）を emptyDir に置くと node の eviction（imagefs 15% の閾値）に近づく。S1 は、空きの大きい node（mainworker-1 は空き約 357 GiB だが CPU の空きが約 3.9）を使うか、専用の node や EPHEMERAL の拡張を infra で決める。
5. **Longhorn**: 既定の SC は replicas 2、dataLocality disabled。実測では incr と no-op が emptyDir の 1.7〜3 倍だった。`dataLocality: best-effort` の SC（cluster スコープ）を試す価値があるが、S0 では試していない（U10）。
6. **Flux**: S1 の namespace を Git 管理にする場合は、`turtton/infra` の `clusters/main/apps` 側に定義を置く（PSA のラベルも含める）。今回の `evorch-s0` は Flux の管理外で、重ならなかった。

**S1 への入力**
- 構成の読み: 「storage は src・cargo-home・DB を Longhorn、target を emptyDir」の B-2 構成。DB の fdatasync p99 は 13.4 ms で要注意（B-4）。
- Pod のサイズ: 8 CPU / 12Gi で `-j8` の cold build は余裕がある（anon 約 5.2 GiB）。軽い lane だけなら 4Gi の Pod に約 4 本、8Gi に約 15 本（12.4。SDK 1 session の標本に基づく粗い値）。
- bwrap を使わない部分（guard の起動・pidfd・subreaper など）は、今の cluster の RuntimeDefault Pod でも動く（T7 PASS）。bwrap が使えないとき sandbox と SDK 境界を fail-closed で止める挙動は、S1 で Pod の中の実物を使って確認する。
- 実施後の cluster の確認結果（Phase 5）: namespace `evorch-s0` は NotFound、`claimRef.namespace=evorch-s0` の PV は 0 件、`status.kubernetesStatus.namespace=evorch-s0` の Longhorn volume は 0 件、PVC に対応した PV `pvc-ccdcb087-…` と Longhorn volume・replica も NotFound。toliworker-3 の DiskPressure は False のまま。

### 12.6 Phase 2 のやり直し（infra PR #219 の反映後、2026-12-11 UTC）

§12.2 の分類 C（G1=0）を受けて、`user.max_user_namespaces` を上げてから、計画の Phase 2（G1>0 の分岐。v0〜v5）をやり直した。node は toliworker-3（Talos v1.12.1、kernel 6.18.2-talos、containerd 2.1.6）。試験に使った evorch の commit は `66b68b03554d47ed717e9d632fcce26c0bfaa3da`（`evorch-core` と `claude-agent-sdk-bridge` 0.3.329 の nix closure を `kubectl exec` で Pod に送った）。生データは repo 外（`$TMPDIR` 配下。この節へ要約したあと削除した）。

**infra PR**: https://github.com/turtton/infra/pull/219（squash merge。merge commit `0936da0cd245d12646566fd98010817a2b530bff`）。`machine.sysctls: {user.max_user_namespaces: "11255"}` を toliworker-1/2/3 にだけ足した（`terraform/talos.tf` の `local.userns_workers`）。cp-1、mainworker-1、worker-1/2 は対象外。
- 適用の経緯: merge 直後の plan に create 1、delete/create 1、update 7 が出た。Tailscale auth key の 30 日ローテーションの期限切れが混ざったためで、このまま apply せずに、承認を得て `terraform-rotate.yml` を手動実行した（key 発行は成功。同じ workflow の node 適用の step は、plan の終了コード判定のため skipped だった）。その後の plan は update 7（read 1）で、apply は `terraform-apply.yml` の `mode=apply`（run 48687292340、main `134fb39a`）で成功した。
- 再起動なし（`.machine.sysctls` は再起動なしで適用できる項目）。全 7 node の `ext-tailscale` だけが再起動した（key 再発行のため）。
- 反映後の確認: `/proc/sys/user/max_user_namespaces` は toliworker-1/2/3 が 11255（cp-1、mainworker-1、worker-1/2 は 0 のまま）。全 7 node が Ready。Tailscale は全 node が接続。Pod は反映前後で Running 183・Completed 20 の同数で、CronJob の入れ替わり以外に差は無く、CrashLoop・Pending は無かった。

**G1**: v0 の `/proc/sys/user/max_user_namespaces` は 11255。

| V | hostUsers | seccomp | procMount | 起動 | baseline 警告（server dry-run） | T0 | T1 | T2 | T2n | T3 | T4 | T5 | T6 | T7 | 失敗理由（要約） |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| v0 | true | RuntimeDefault | Default | 起動 | なし | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | PASS | seccomp（Seccomp: 2）が `unshare` を拒否。`bwrap: No permissions to create a new namespace` |
| v1 | true | Unconfined | Default | 起動 | seccomp | PASS | PASS | FAIL※ | PASS | FAIL | FAIL | FAIL | FAIL | PASS | T3〜T6: `Can't mount proc on /newroot/proc: Operation not permitted`（`/proc/{sys,bus,fs,irq,...}` が container にマスクされている） |
| v2 | false | RuntimeDefault | Default | 起動 | なし | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | PASS | v0 と同じ（seccomp が拒否） |
| v3 | false | Unconfined | Default | 起動 | seccomp | PASS | PASS | FAIL※ | PASS | FAIL | FAIL | FAIL | FAIL | PASS | v1 と同じ（proc の mount） |
| v4 | false | RuntimeDefault | Unmasked | 起動 | **なし** | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | FAIL | PASS | seccomp が拒否（`/proc` のマスクは無い） |
| v5 | false | Unconfined | Unmasked | 起動 | seccomp | PASS | PASS | FAIL※ | PASS | **PASS** | **PASS** | **PASS** | **PASS** | PASS | — |

- v5 の T5: `{"pid1":"bwrap","ifaces":"lo","direct":"ENETUNREACH","relay":"pong"}`。T6: `2.1.329 (Claude Code)`。T3: `pid1=bwrap procs=5`。T2n（`api.anthropic.com:443`）は v1/v3/v5 で `connected`。
- ※ **T2 の FAIL は試験の厳しすぎる条件による**。理由は `unexpected interfaces: lo tunl0 sit0 ip6tnl0`。新しい network namespace を作ると、host の kernel module（ipip・sit・ip6_tunnel）の fallback device `tunl0`・`sit0`・`ip6tnl0` が（down、アドレス無しで）自動で現れる。scratch の試作（これらの module が無い環境）では PASS だった。v5 で同じ内容を、interface が lo だけという条件を外して再実行し、workspace への書き込み可、`/etc` は書き込み不可、`1.1.1.1:443` への直接接続はブロック、`/proc/net/fib_trie` のアドレスは 127.0.0.0/8 だけ、default route 無し、を確認した（`/sys/class/net` は pod の netns のままで当てにならないので使っていない）。分離としては成立しているので、**T2 は条件を直した上で実質 PASS とみなす**。S1 の起動確認は、interface を数えるのではなく、アドレスを持つ interface が lo だけであること（T5 の `ifaces` と同じ見方）にする。
- v5 は `hostUsers:false` で起動できた。§12.2 の `no space left on device`（`max_user_namespaces=0`）は消えた。Pod の中の `max_user_namespaces` は 2147483647（user namespace の中の値）、uid_map は `0 <host の大きな offset> 65536`（Pod ごとに 65536 個の uid）。
- v2/v4 が RuntimeDefault で全滅するのは、仮定していた containerd の RuntimeDefault seccomp が `CAP_SYS_ADMIN` 無しの `unshare`/`clone(CLONE_NEW*)` を拒否する、という点が実測で確認されたことを示す（`Seccomp: 2, Seccomp_filters: 1`）。userns 内でも同じ。
- v3（Unmasked 無し）で T3〜T6 が落ち、v5 で通るので、**`procMount: Unmasked` は必須**（U3 の確認）。v5 と v1/v3 の差は、`/proc` のマスク（`E-proc_overmounts`）の有無。
- server dry-run の PSA: `hostUsers:false` + `procMount: Unmasked`（v4）は `baseline:latest` で警告が出ない。警告が出るのは seccomp `Unconfined` だけ（`kubectl label --dry-run=server ... enforce=baseline` は v1・v3・v5 を `seccompProfile` で指摘）。計画は 1.35 で Unmasked も拒否されると見込んでいたが、この cluster ではそうならなかった（apiserver の feature gate は確認していない）。

**判定（I-2〜I-5）**
- **I-2「動く」**: v5 が満たす（T2 は上の※の条件で）。ほかの 5 構成は満たさない。
- **I-3 W（最小の構成）= v5**: `hostUsers:false` + seccomp `Unconfined` + `procMount: Unmasked`。3 つとも緩めないと、T3〜T6（pid namespace を分ける shell、MinimalSandbox、SDK 推論境界）が通らない。
- **I-4 分類 = B**（W が Unconfined と Unmasked を必要とする）。A（baseline のまま）でも D（設計変更）でもない。
- **I-5 部分的に動く構成**: v1/v3（Unconfined だけ、Unmasked 無し）は T0・T1・T2n が PASS で T3〜T6 が FAIL。**probe（T1）は PASS するのに SDK の起動（T5/T6）で初めて失敗する**ことを実測で確認した。S1 の起動確認は、T1 の probe だけでなく T5 と同じ方法（`/proc` を mount する）で行う必要がある。
- T7（process-guard の smoke）は 6 構成すべてで PASS（RuntimeDefault・uid 1000・Capability 無しでも動く）。

**S1 への入力**
- **securityContext（W）**: Pod の `hostUsers: false`、`securityContext.seccompProfile.type: Unconfined`、`runAsUser`/`runAsGroup: 1000`（`runAsNonRoot: true`）、コンテナの `procMount: Unmasked`、`allowPrivilegeEscalation: false`、Capability は追加しない（`CapEff` は 0 のまま bwrap が動いた）。`automountServiceAccountToken: false`。
- **PSS（Pod Security Admission）**: baseline は seccomp `Unconfined` を拒否するので、そのままでは W の Pod は入らない。S1 の namespace は **`enforce: privileged`** にする（簡単で、S0 の `evorch-s0` と同じ。推奨）。baseline を保ちたい場合の候補は `machine.seccompProfiles` の Localhost profile（`unshare`・`clone` の namespace flag・`mount`・`umount2`・`setns`・`pivot_root` などを許す）だが、**未試験**（v4 が示すとおり RuntimeDefault では足りず、profile の内容はこれから決める。infra 側で node に profile を置く変更が要る）。`hostUsers:false` + `procMount: Unmasked` 自体は baseline で警告が出ない。
- **host の sysctl**: toliworker で `user.max_user_namespaces=11255`（infra PR #219）。Pod ごとに user namespace を 1 つ使い、その中で bwrap が入れ子を作るたびにさらに使う。この値が上限としてどう数えられるか（階層ごとか、node 全体か）は未確認だが、今の規模（Pod 数と lane の並列数）では 11255 に遠く及ばない見込み。S1 で evorch の Pod を toliworker-1/2/3 のどれにでも置くなら、3 台とも対象になっている（今回の PR で足りる）。
- **B1（idmap）**: `hostUsers:false` + Longhorn（ext4）の PVC で、volume は `idmapped` オプション付きで mount された。`fsGroup: 1000` を付けると、Pod の中で `/vol/longhorn` は `0:1000 2775`、uid 1000 で作ったファイルは `1000:1000` で書き込み・読み出しとも成功した（`65534` には見えない）。→ I-6 の B1 は成立。B2（製品の `sandbox` と `claude_agent_sdk_profile` の試験を Pod の中で実行）は、cargo の build が要り時間もかかるので実施していない（未判定）。
- **S0-C（Pod 内の core 待機時 RSS）**: v5 の Pod で `evorch-core --config-dir <空の dir> --web --foreground` を起動すると、`status: ready`、`web: 127.0.0.1:7878` で起動した。起動 9 秒後から 54 秒後まで **VmRSS 67,764 kB（約 66 MiB）、RssAnon 17,396 kB、14 スレッド**で一定。lane も SDK session も無い空の状態の値で、ローカルの値（§12.4。core p50 約 1,085 MiB）は GUI 起動中の core に lane が載った状態で、比べられない。core は起動の約 55〜60 秒後に終了した（`kill` はしていない。クライアントを接続していない状態で、終了の理由は調べていない）。
  - 注意: `XDG_RUNTIME_DIR` を 0700 にしないと `evorch-core: unsafe core IPC path` で起動しない（今回は `mkdir` の既定の 0755 で一度失敗した）。
- **片付け（Phase 5）**: namespace `evorch-s0` は NotFound、`claimRef.namespace=evorch-s0` の PV は 0 件、`status.kubernetesStatus.namespace=evorch-s0` の Longhorn volume は 0 件、PVC に対応した PV `pvc-da6b5c68-…`・Longhorn volume・replica は NotFound、toliworker-3 の DiskPressure は False。

### 12.7 S1 W3: trial in temporary namespaces (2026-12-11 UTC, toliworker-3)

Image `ghcr.io/turtton/evorch-pod@sha256:30b8edff6e39591b8283ea9248b5a91eebbae15c0ee1b2ec496faff91f8563ca` (evorch main `1ff6140c`), manifests of turtton/infra#225, in the temporary namespaces `evorch-s1-probe` and `evorch-s1-control` (PVC: home 5Gi, nix 20Gi). Every namespace, PV and Longhorn volume of the trial was removed afterwards (0 left).

**Results**

| item | result |
|---|---|
| P1 start | Pass. PVC root, `/nix`, `/nix/store` are `1000:1000 755`; `/run/evorch/xdg` is `700` without setgid; the verified marker exists. First `nix-seed` 58 s; after `kubectl delete pod` the seed took 1 s (`already verified`) and the core was Ready after 19 s; the old core sealed its clean stop in 85 ms (`revision=3`), with no `did not adopt` or `needs attention`. |
| P3 idle exit (H1) | Pass. With `idle_grace_secs=60` the core exited 60 s after ready with status 0; with a very long grace it was still running after 626 s. This confirms that the idle exit was the cause of the S0 exit after about 60 s. |
| P4 Nix boundary | Pass (partial). In the bwrap shells (isolated and network) `/nix/store` is read-only, `nix build` fails at `/nix/var/nix/db/big-lock`, and there is no daemon socket. A plain `kubectl exec` can write to `/nix` (by design; the operator is trusted). The `unsandboxed` path and real lane shells are checked in W5. |
| P5 NetworkPolicy | Pass. Before the policies the pod reached kube-dns, `kubernetes:443` and its backend `:6443`, the kubelets `:10250`, `192.168.10.100:8006`, other namespaces' services and backends, public 80/443/8443 and `100.100.100.100:80`. After them only DNS and public 80/443 are open (attic and github.com work). Every blocked destination shows `Policy denied DROPPED` in Hubble on the node's cilium-agent; ingress from another namespace to the pod IP (8080, 7878) is dropped. The allow rule for the real Tailscale proxy is not tested yet (W4-B). |
| P6 CLI | Pass. `evorch-pod-cli core quarantine list` reaches the managed core; `run` and `core quarantine list` against a configuration without a core fail without starting anything (`EVORCH_CLI_NO_START=1`); the core container keeps its single `evorch-core` (PID 1, same start time); `aux` has its own PID namespace. |
| P2 dev shell publish | **Not verified.** See below. |

**Cause found (dmesg of toliworker-3)**: the first attempt ran the dev shell publish (`devenv-warm`) as an init container with a 2Gi limit.
- The nix evaluation reached the limit (`memory: usage 2097152kB, limit 2097152kB, failcnt 51662`, `anon 2035138560`, `Killed process … (nix) anon-rss:1975904kB`).
- During the second run the node's memory PSI rose and the Talos OOM controller fired 46 times in two minutes, killing cilium (39), alloy (5) and longhorn-manager (1); the Longhorn engines on the node dropped (volumes of `forgejo-db` and others were affected). Disk and iSCSI errors appeared only after that, so the cause is the load, not a disk fault.
- With a 6Gi limit, `max-jobs = 1` and `cores = 2`, memory PSI stayed 0 (lowest node availability 14,860 MiB), but the writes (the closure is 5,524,740,760 B, 299 paths) drove the node's `io full avg10` to 40–50% (peak 50.79) for more than a minute. The run was stopped by the rule below before it finished, so its duration and total I/O are unknown. The seed of the image alone peaked at 29%.

**Stop rules used for every run**: memory `full avg10` above 5; `io full avg10` above 20 for 60 s; any Longhorn volume not healthy (a freshly created volume of the trial gets 90 s to become healthy the first time; any other volume stops it at once). The watcher is a separate job started before the apply; it deletes both namespaces when a rule is hit. (The first watcher counted the trial's new volumes as unhealthy and stopped a healthy trial; the 90 s grace was added after that.)

**Decision (lead, 2026-12-11)**: `devenv-warm` is removed from the StatefulSet's init containers (turtton/infra#225). The dev shell is prepared by hand when needed (`docs/dev/cluster-pod.md`, "Preparing the dev shell"), with a 6Gi memory limit, `max-jobs = 1`, `cores = 2`, and not next to busy database volumes. How to prepare it reliably (pushing the closure to attic beforehand, a dedicated node, I/O limits) is an open issue.

**Known limit (same as a local run)**: a shell with the `network` or `unsandboxed` tool shares the pod's loopback and can reach the Web API on `127.0.0.1:7878` and the `socat` listener on `:8080`. No authentication or restriction is added; the pod and the tailnet are trusted environments managed by the user.

### 12.8 S1 W4–W6: the production pod and what it showed (2026-12-11 to 2026-12-14 UTC, toliworker-3)

Merged for S1: turtton/infra#224 (ACL, `tag:evorch`), #225 (the app), #226 (sysctl, below), #227 (image digest, 12-14); turtton/evorch#1715 (dev shell cache), #1716 (image), #1758 (tini, first thread through the Web API, `evorch-offline`). Runbook: `docs/dev/cluster-pod.md`.

**W4 (production, read-only checks).**
- `apps` Ready, `evorch-0` 2/2 on toliworker-3; PVCs home 30Gi and nix 50Gi Bound and healthy; PSS labels (`enforce=privileged`, `warn`/`audit=baseline`) and the quota as designed.
- `https://evorch.taile2777.ts.net/api/v1/health` returns 200; a request with the served Origin works, `Origin: evil.example` gets 403. The Tailscale proxy's labels match the NetworkPolicy; the W3 drop table was reproduced (DNS and public 80/443 only).
- RBAC (W4-C, by the user): `exec evorch-0 -c core` works over WebSocket and SPDY, logs work; Forbidden for another namespace's exec, secrets, other pods, `create pods` (`exec evorch-1` gives NotFound, not Forbidden, because the resource name does not exist).

**What W5 found.**
- **bwrap isolation check failed in the pod** (`network namespace is not loopback-only`): a new network namespace on the toliworkers got the kernel's fallback tunnel devices (`tunl0`, `sit0`, `ip6tnl0`). Fixed on the nodes by `net.core.fb_tunnels_only_for_init_net=1` (infra#226, applied to the three toliworkers and checked with `talosctl read`; the interfaces of a lane shell are then only `lo`). The check itself is too strict for such hosts: turtton/evorch#1751. Isolation was not weakened.
- **A thread made by `evorch-pod-cli run` cannot be continued from the Web** (its run ends, the SDK session copy goes): turtton/evorch#1761. The first thread is therefore made through the Web API (#1758).
- **`NotPlanLogin` intermittently**, also on a first launch: turtton/evorch#1762.
- **Zombie / clean stop**: see "R7-Pod" below, turtton/evorch#1763.
- Config: `sdk_live.bundle` must be replaced after an image update (protocol 12 vs 13, turtton/evorch#1738; runbook "Updating the image").

| item | result |
|---|---|
| login (L1/L2) | Done by the user in the pod with the pinned CLI; the store is on the PVC; `expected_account` matches. |
| U1/U2/U4 | Pass: the first thread is recorded; a Web `send_chat` completes a turn and the SSE stream delivers it; a lane can be started from the Web. U3 (closing the browser in the middle of a turn) was left to the user and is not recorded; R7-PC below covers a lane running with no client of the worker connected. |
| A1 | Pass: a new Web thread gets a generated title. |
| A2 | Not reachable: `EntryRouter::classify` has no production caller, so the routing request does not happen in a running core. |
| A3 | Pass: a `network` shell ran `git fetch origin` (exit 0) after the automatic review. |
| A4 | Not exercised: the orchestrator model declined to start the lane. |
| A5 | Pass: with the review route pointed at a profile without credentials, the `network` request was refused (`escalation review model failed`) twice, with no fallback to another profile. |
| N2/N4 | Pass: no daemon socket; interfaces `lo` only, no routes. |
| N3/N7 | Covered by W3-P4 (the orchestrator declined to run the write test). |
| N1/N5/N6 | Not done: they need the dev shell publish (turtton/evorch#1737). |

**Image update on 2026-12-14** (digest `sha256:a03d4b31014dbd1311e6a9196784970ca3a03199592dc9f0409cd9d580ad4d59`, evorch main `cc765bd2`): infra#227 merged 12:48 UTC; the pod was recreated and 2/2 at 12:51:15 (new UID `a63cd299…`; 4 containers with the new digest); node PSI during the update: memory 0, io peak 17.85 (rule: 20). PID 1 is `tini -g -- evorch-core …`. Zombies: 3 before, 0 after. The first core of the new build did not adopt the old clean stop (`storage_version mismatch sealed=116 current=117`), as expected for a build boundary; a restart of the same build with no live session adopts it (`clean-stop-05a855e4…`, revision 3, 90 ms).

**R7-PC: a pseudo-disconnect, not a stopped PC.** The user could not switch the PC off for 30 minutes, so the connection was cut in a simulated way. *The PC itself kept running.* What was done: the worker closed every connection it had opened (Web/SSE clients, `kubectl exec`/logs/watch, the PSI watcher) and sent nothing to the cluster for 33 minutes, waiting in a local shell `sleep`. The user's own core, Tailscale and PC network settings were not touched, and no one outside the worker was asked to disconnect. So the test shows that a lane keeps running with no client of the worker connected; it does not show what happens when the PC (and its Tailscale node) is off.
- Lane `lane-run-01m9tab6pavdypacjj64ep5gw0` (150 steps; each step: an isolated shell call `sleep 20; echo "step K <time>" >> s1-progress-w6a.log`, about 21 s per step).
- k1: step 4 at 13:04:08. Disconnected from 13:04:45 to 13:37:45 (33 min). k2: step 98 at 13:37:52, i.e. **94 steps in the window (k2 ≥ k1 + 30)**. The log had 98 lines, no gap, no duplicate; the lane went on to step 150 (13:56:43), still 150 lines, no gap, no duplicate.
- Observable connections: the core's own count (`running.clients`, Unix plus Web SSE clients) was 1 before and 1 after; it is not a client of the worker's, and whether the user's browser was connected in between is not known (Web connections leave no log line; the core log has no Unix connection between 13:04:45 and 13:37:45).
- Recovery state: `needs attention` stayed at 11 runs (the criteria below), the lane's runs are not among them, quarantine and graphs 0, the pod UID and restart counts unchanged. The node was not monitored during the window (the watcher queries the cluster); the lane's load is one `sleep` shell.
- Other: the first worker of the lane failed with `NotPlanLogin` and the orchestrator opened a second one which ran all steps (#1762). `sandbox shell CPU quota unavailable error=host busctl not found cores=7` is logged for the lane's shell (no systemd user manager in the image: the documented fallback is used).
- A lane cannot be stopped from the Web API in this build: `stop_chat` is refused with `stop_target_changed` for the lane's root in `waiting_for_user` (root-only and subagents forms), `stop_run` answers "the agent is no longer active in this conversation", and `close_lane` (discard) is accepted but does not stop the running worker. The test lane was left to finish its 150 steps.

**`needs attention`, and how R7 was judged.** The 10 runs "without committed capture evidence" are the remains of three clean stops that did not finish (between 09:01 and 09:12, before the init was added); they are not data of this test and nothing deleted them. The plan's stop-point criterion (no `needs attention`) was therefore replaced by: no `did not adopt` after a same-build restart; the count of `needs attention` not above the basis (10, then 11 after the first stop with a live session); no run of the test lane in it; quarantine and graphs 0. How to clear the old runs is a follow-up (delete their threads or recreate the core state; both delete data).

**R7-Pod: not passed, stopped by turtton/evorch#1763.** A clean stop (`evorch-pod-cli core stop --yes`, and so also the kubelet's SIGTERM on a pod deletion) with a live SDK session does not finish; with no live session it seals in 90–115 ms.
- Two stops with one live session on the pod with `tini` (and three before it, with the core as PID 1, 8 / 1 / 1 sessions): each stayed in `stage="reap"` with no further log line, ended about 85 s later by the watchdog (`Clean-stop result unconfirmed`), and the next core reported one more run (10 → 11 → 12 with `tini`).
- Sampling of `/proc` every 4 s during the last of these stops: 4 s after the request the bridge's whole tree (bwrap, node, claude) is gone; only the guard's launch helper (`comm 5`, a **direct child of the core**) remains, as a zombie, and stays one until the core ends. The core's threads are idle (futex / epoll). So `tini` (PID 1) cannot help: the zombie is not an orphan.
- Cause (read in the code, not yet confirmed by a change): `ledger.reap_all_children()` of the clean stop has no time limit and waits for the *owner* to reap the leader; the owner of an idle SDK session (`Slot::Idle` in the hub, kept for a resume) is only reaped by `Session::retire_with`, which nothing calls at a clean stop. A fix is a product change (retire idle sessions at a clean stop, keep their copies, bound the reap), outlined in #1763. Until then a pod deletion or `core stop` with live SDK sessions leaves them for recovery by hand.

**Known limits / out of scope.** From a `network` or `unsandboxed` shell of the pod the loopback Web API is reachable, as on a local machine (no extra authentication). The dev shell is not published (#1737). Test threads, `config.toml.pre-model` and `config.toml.pre-bundle-update` remain in the pod's home volume.

## 13. Sprites 2 PoC 実測結果と推奨

実施 2026-12-26 02:21〜03:53（UTC）。対象は Fly.io Sprites 2.0（2026-12-15 GA）、commit は §11 と同じ `e4a7163d50bd19b69d956b087ebafc3a9e36e155`。前回の結果は §11。§11.4 の「保留」は Sprites 1 についての判定で、Sprites 2 の判定は本節を優先する。

### 13.1 結論

**推奨: 「条件付き採用」（lane の build/test 実行環境として。agent loop はローカルのまま）。**

- **32 GB / 16 vCPU では前回の問題が解消した。** cold build B は 244〜250 s（前回 3,132〜4,354 s、ローカル 346 s）。差分ビルドは葉 52〜55 s・中核 88〜93 s（前回 2,791・4,298 s、ローカル 61・135 s）。
- **16 GB は今も不安定。** balloon が空きメモリを回収し、page cache の需要では戻らない。cold build B は 332〜674 s とばらつき、checkpoint から fork した直後の葉の差分は 691〜1,465 s かかった。
- support テストは 16 GB の 2 台で **4,397 件すべて pass**（前回の失敗は再現せず。前回の原因は未特定のまま）。
- 今回の実費は usage 記録の換算で約 $1.6（`fly billing` への反映は未確認）。

**採用の条件**

1. **RAM は 16 GB を超える指定にする**（20 GB と 32 GB で balloon が 0 なのを確認。16 GB 超は要求量の全量が稼働秒に課金される）。
2. **常時稼働させない。** 32 GB を起こしたままにすると RAM だけで $0.70/h（900〜1,030 h/月で $630〜721）。auto-idle で寝かせ、長いジョブだけ lease を張る。
3. lane の作業場所は **durable disk** にする（32 GB では ephemeral と同じ速さで、cold stop 後も残り、checkpoint/fork できる）。ephemeral は使い捨ての検証用。
4. 長いジョブは detached で起動し、keep-awake lease の更新か `--no-auto-idle` を使う。cold stop（spend limit 到達を含む）でプロセスは消えるので、再実行できる形にする。
5. Sprite ごとの spend limit と org の billing alert を併用する（spend limit は約 5 分間隔の判定で、cold storage は対象外）。

### 13.2 条件と方法（§11 との違いを含む）

| 項目 | 内容 |
|---|---|
| 環境 | image `s2-default`（Ubuntu 26.04.1、kernel 6.1.189-s2、Xeon 2.90 GHz）。region は公式 docs 上 `iad` のみ。org は Developer Plan |
| CLI | `nix run nixpkgs#flyctl` は **v0.5.28** で、nixos-unstable と master も同じだった。公式 tag `v0.5.42`（commit `0981b87b`）を nixpkgs の derivation の override と Go 1.27.5 で build して使用（グローバルには入れていない） |
| toolchain | rustc/cargo 1.99.0（upstream）、clang + mold 2.40.4、bubblewrap 0.11.1 |
| 環境変数 | `CARGO_PROFILE_DEV_DEBUG=0`、`CARGO_PROFILE_TEST_DEBUG=0`、`RUSTFLAGS="-C linker=clang -C link-arg=-fuse-ld=mold"`、`CARGO_BUILD_JOBS=<vCPU 数>`。`CARGO_INCREMENTAL` は未設定（incremental 有効。CI の実効値と同じかは未確認） |
| build A | `cargo build --locked -p evorch --bin evorch -p evorch-js-worker --bin evorch-js-worker`（target を空にしてから。`cargo fetch` は事前に実施し、時間に含めない） |
| build B | `scripts/ci-test-groups.json` の support の `-p`/`-F` で `cargo nextest list --list-type binaries-only`（target を空にしてから） |
| 差分 | `crates/issue-report/src/lib.rs`（葉）/ `crates/event-bus/src/lib.rs`（中核）を `touch` して build B |
| テスト | CI と同じ product artifact（release）を作り、`scripts/run-test-group.sh` で cache → io → remaining。**CI の「Core exec handoff and recovery proof fixtures」は実行していない** |
| CPU 秒 | `sprite-workload` cgroup の `cpu.stat` `usage_usec` の差分（§11 と同じ指標） |
| memory | 同 cgroup の `memory.current` を 2 s ごとに標本化（avg/peak）、`/proc/meminfo`、`/proc/vmstat` の balloon 計数 |
| I/O | **`io.pressure` は測れない**（guest kernel に PSI が無い）。代わりに `/proc/stat` の iowait と `nbd0` の diskstats。iowait は `io.pressure full` とは別の指標で、値を直接比べられない |
| disk | Sprite の root disk は 1 つで、durable か ephemeral を作成時に選ぶ。そのため「target の置き場所」の比較は **2 台の Sprite**（全ファイルがその disk）で行った |
| 回数 | 各構成 1 回ずつ。比較対象のローカル値と §11 の値は §11.1 の既存値（再測定していない） |

### 13.3 ビルドとテスト

wall 秒（括弧内は CPU 秒）。

| 指標 | §11 Sprites 1（8 CPU/16 GB） | ローカル 24 thread / taskset 4 | 16 GB 8 vCPU durable | 16 GB 8 vCPU ephemeral | 20 GB 16 vCPU ephemeral | 32 GB 16 vCPU ephemeral | 32 GB 16 vCPU durable |
|---|---|---|---|---|---|---|---|
| cold A | 108〜219（389〜434） | 116 / 118（300 / 261） | 90（320） | 82（305） | 68（325） | 65（325） | 64（315） |
| cold B | 3,132〜4,354（2,232〜2,693） | 346 / 432（1,335 / 1,093） | **674**（1,768） | **332**（1,758） | **264**（1,894） | **244**（1,905） | **250**（1,859） |
| no-op B | – | – | 6.3 | 3.3 | 2.1 | 1.6 | 10.0 |
| 差分（葉） | 2,791 | 61 / 71 | 132（292） | 103（289） | 85（383） | 55（373） | 52（377） |
| 差分（中核） | 4,298 | 135 / 163 | 186（477） | 135（457） | 118（568） | 88（641） | 93（589） |
| テスト 3 suite | 約 400（約 1,600）、失敗あり | 約 106 / 約 295、全 pass | 371（1,243）、全 pass | 355（1,239）、全 pass | – | – | – |

テストの内訳（durable / ephemeral の wall 秒）: cache 434 件 11.7 / 10.9、io 51 件 6.7 / 6.4、remaining 3,912 件 352 / 338。default 4,397 件で §11 の件数と一致。テストの並列度は nextest 既定の 4。テスト用の product artifact（release build）は 352 / 343 s、test inventory は 20 / 16 s。

**主要な生値**（GB = 10^9 byte、avail = MemAvailable の最小、balloon = 平均）

| 構成・step | iowait % | nbd 読 / 書 GB | cgroup peak GB | avail GB | balloon GB |
|---|---:|---:|---:|---:|---:|
| 16 durable cold A / B | 5.8 / **48.4** | 3.2 / 2.0、**98.5** / 28.3 | 3.7 / 9.8 | 0.42 / 0.61 | 12.0 / 10.5 |
| 16 durable 葉 / 中核 | 55.9 / 52.9 | 19.7 / 14.3、27.8 / 19.9 | 9.8 / 9.8 | 4.2 / 3.2 | 6.6 / 6.6 |
| 16 ephemeral cold A / B | 3.0 / 8.7 | 3.3 / 2.2、8.6 / 28.3 | 3.9 / 8.3 | 0.54 / 0.85 | 12.4 / 8.8 |
| 16 ephemeral 葉 / 中核 | 44.7 / 35.6 | 20.7 / 15.0、25.6 / 19.9 | 8.3 / 8.3 | 3.3 / 3.4 | 8.1 / 8.3 |
| 20 ephemeral cold B / 葉 / 中核 | 8.9 / 47.8 / 40.4 | 0.20 / 28.4、14.4 / 14.5、19.1 / 19.9 | 20.5 / 20.4 / 20.4 | 8.9 / 10.0 / 10.4 | 0 |
| 32 ephemeral cold B / 葉 / 中核 | 6.0 / 29.0 / 30.4 | 0.18 / 28.4、0.05 / 11.2、3.9 / 16.5 | 33.0 | 21.1 / 22.7 / 21.8 | 0 |
| 32 durable cold B / 葉 / 中核 | 7.9 / 31.7 / 33.8 | 0.17 / 27.9、0.05 / 10.1、4.9 / 16.2 | 33.2 | 21.4 / 21.6 / 21.9 | 0 |

disk 使用量は §11 とほぼ同じ: `target/` 28.3 GB（cold B 後）〜34.4 GB（テスト後）、cargo-home 1.3 GB、clone 0.16 GB。root 全体はテスト後 43.5 GB。

### 13.4 メモリ

| 指定 RAM | MemTotal | アイドル時の balloon / MemAvailable |
|---|---:|---|
| 16 GB | 15.64 GiB（16.8 GB） | 起動直後は約 14.0 GB available。数分後には balloon が約 15 GB を回収し、available 0.8〜1.0 GB |
| 20 GB | 19.55 GiB | 0 / 約 20 GB |
| 32 GB | 31.37 GiB（33.7 GB） | 0 / 約 33 GB |

page cache と匿名メモリの確認（`target/` の大きいファイルから 12 GB を 2 回読み、その後 1 GiB ずつ確保）:

| | 16 GB（ephemeral） | 32 GB（ephemeral） |
|---|---|---|
| 読み込み 1 回目 / 2 回目 | 47.3 / 48.3 s | 47.2 / **5.0 s** |
| 読み込み後の Cached | 0.8 GB（balloon 15.5 GB のまま） | 12.1 GB |
| 匿名メモリの確保 | 13 GiB（試験の指定値）まで成功。数秒で balloon が戻る（2 GiB 目の確保は 3.3 s） | 24 GiB（試験の指定値）まで成功 |
| 解放後 | 約 30 s で balloon 15.7 GB に戻る | 変化なし |

- 前回の「16 GB のうち約 7〜8 GB しか見えない」は、**プロセスのメモリについては解消、page cache については 16 GB では解消していない。**
- 「16 GB 以下は使用量課金なので balloon が空きを回収し、16 GB 超は要求量課金なので回収しない」という対応は**観測からの推定**で、公式の説明は確認していない。
- 16 GB の結果のばらつき（durable の cold B は ephemeral の 2.0 倍、nbd 読み 98.5 GB 対 8.6 GB）は、balloon の大きさの違い（平均 10.5 対 8.8 GB）と合う。disk の種類の影響とは分離できていない。32 GB では disk の種類による差はほぼ無い。

### 13.5 disk と I/O（16 GB の 2 台、fio）

| 指標 | durable | ephemeral |
|---|---:|---:|
| seq write / read MiB/s（1 MiB、direct） | 271 / 257 | 277 / 277 |
| 4 KiB randrw IOPS r / w | 1,447 / 1,457 | 11,918 / 11,921 |
| 同 clat p99 ms r / w | 52 / 177 | 46 / 46 |
| fdatasync p50 / p99 ms | 1.07 / 2.61 | 0.40 / 0.83 |

guest からはどちらも `/dev/nbd0`（host 側へ接続）。storage write request は、full pipeline 1 回で durable 約 2.8 万、ephemeral 約 130。意図しないジョブの強制終了は起きなかった（観測は約 1.5 時間だけ。nbd の再マウントが起きたかは guest の log で確認していない）。

### 13.6 長時間ジョブ、停止、復帰

- **10 分超の detached 完走:** durable は `--no-auto-idle` で 32 分、ephemeral は 1 時間の keep-awake lease で 24 分、どちらも全 step が rc=0。§11 で必須だった guest 内の Tasks API heartbeat は使っていない。
- **hold なし:** ephemeral で detached の heartbeat を起動して放置すると、30 s（既定の idle timeout）で warm stop になり、31 行でプロセスが終了した（VM は再起動していない）。durable ≤16 GB の suspend（メモリを保存）は未試験。
- **cold stop（ephemeral、完走後）:** `stop --cold` 2.7 s、次の最初の exec 5.3 s（稼働中の exec は約 1.2 s。どちらも flyctl の時間を含む）。clone、`target/`、registry、apt で入れた mold、追加した toolchain がすべて消え、image の状態に戻った。
- **cold stop（durable、差分ビルドの開始 60 s 後）:** stop 3.9 s、次の最初の exec 4.0 s。cargo/rustc は終了し、clone、`target/`、apt と toolchain は残った。同じ差分ビルドの再実行は rc=0、249 s（中断前の温まった状態では 186 s。page cache が空で nbd 読み 45 GB）。
- 1 時間を超える idle からの復帰時間は測っていない。
- 運用上の注意: `fly sprites exec --file`（v0.5.42）で送ったファイルは root 所有になり、`/home/sprite` 配下では mode 0600 で sprite ユーザーが読めなかった。`chown` してから使う。

### 13.7 checkpoint と fork

- テスト後の durable Sprite（disk 43.5 GB 使用）で checkpoint 作成 1.6 s、fork 3.3〜4.5 s、fork 直後の最初の exec 2.7〜5.6 s。
- **checkpoint のサイズは表示されない**（`checkpoint info --json` は id、作成時刻、comment だけ）。usage API の保存量は稼働中に約 17 GiB まで増えた（disk 使用量より小さい）。cold stop 後の 10 分区間は 0 と表示され、checkpoint の課金サイズは確認できなかった。

fork した Sprite の最初のビルド（build B、wall 秒。括弧内は nbd 読み GB）:

| | no-op | 葉の差分 | 中核の差分 |
|---|---:|---:|---:|
| 元の Sprite（温まった状態、16 GB durable） | 6.3 | 132（20） | 186（28） |
| fork → 16 GB ephemeral | 16.0 | 691（163） | 967（229） |
| fork → 16 GB durable | 8.7 | 1,465（346） | 打ち切り（255 s 経過で 57） |
| fork → 32 GB 16 vCPU durable（起動前に構成変更） | 13.2 | **113**（17） | **129**（16） |

fork で再ビルドは起きず、cache はそのまま使える。最初の差分には遅延読み込みの分（32 GB で温まった Sprite の 52 s に対して 113 s）が乗る。16 GB の大幅な悪化は page cache 不足が主因。

### 13.8 費用

**設定:** org の billing alert $40（既存を再利用。実施後も未到達）。Sprite ごとの spend limit は 16 GB の 2 台が各 $6、16 GB の fork 2 台が各 $4、32 GB の 2 台が各 $6、32 GB の fork が $3、20 GB が $3（合計 $38）。作成した 8 台と checkpoint はすべて削除し、終了時の Sprite 一覧は 0 件。

**実費:** `fly billing` は 03:52 時点で **$1.24（前回 §11 の PoC 分）のままで、今回分は未反映**。`fly sprites usage`（02:00〜03:52、記録は partial）を list price で換算すると次のとおり。

| 項目 | 使用量 | USD |
|---|---:|---:|
| CPU | 8.93 CPU-h | 0.34 |
| RAM | 39.97 GiB-h | 0.87 |
| storage writes | 67,159 requests | 0.34 |
| hot storage | 13.3 GiB-h | 0.01 |
| cold（stored） | 17.1 GiB-h | 0.00 |
| 合計 | | **約 1.56** |

**月額の見積もり**（§11.3 と同じく 900〜1,030 lane 時/月、同時 7 lane、ローカルの Cargo 時間 18〜72 h）。追加の仮定: Sprite の稼働は Cargo 時間 × 1.2（起動と idle の端数）、CPU は Cargo 時間 × 3 core × 1.4（今回の Sprite/ローカルの CPU 秒比は約 1.3〜1.4）、durable の write request は full pipeline 並みの約 4.3 万/稼働時間（通常の作業より多いはずなので上限寄り）。テストは今回ローカルより約 3 倍遅く、テストの比率が高いと稼働時間は増える。

**S1（build/test だけを Sprite で実行）:**

| 内訳（低〜高） | 20 GB | 32 GB |
|---|---:|---:|
| RAM（22〜86 h） | $9.5〜37.8 | $15.1〜60.5 |
| CPU（76〜302 CPU-h） | $2.9〜11.6 | $2.9〜11.6 |
| **durable**: hot + writes | $5.2〜20.5 | $5.2〜20.5 |
| **durable**: cold 7 環境 × 34 GB | $4.8 | $4.8 |
| **durable 合計** | **$22〜75** | **$28〜97** |
| **ephemeral 合計**（雛形 1 台の cold $0.7 を含む） | **$13〜50** | **$19〜73** |

- close 後 7 日保持（約 66 環境を durable cold）なら、durable 合計に約 $40 を足す。
- §11.3 の「全期間 hot」の条件（$117/月〜）は当てはまらない（公式 docs では hot storage は稼働中だけ課金）。
- **S2（lane 時間中ずっと起こしておく）は 16 GB 超では使えない**: RAM だけで 20 GB は $394〜451、32 GB は $630〜721/月。auto-idle で寝かせれば S1 に近づく。
- ephemeral は安いが、cold stop のたびに cache が消える。準備済み checkpoint から ephemeral を fork して使う形で、32 GB の ephemeral fork の初回ビルドは未測定。

### 13.9 事前調査との差と未確認事項

- **事前調査と合っていたこと:** 既定より大きいサイズの指定、ephemeral disk の cold reset、sequential write 約 250 MB/s、16 GB 超の要求量課金、checkpoint/fork。
- **差・追加で分かったこと:** nixpkgs の flyctl は 0.5.28 で、要件の 0.5.34 に届かない（0.5.28 で動くかは試していない）。guest に PSI が無い。exec から見える `/sys/fs/cgroup` は workload の cgroup を含まない（cgroup2 を別に mount して読んだ）。16 GB では balloon が残る。
- **未確認:** egress policy の強制とログ（今回は制限なしのまま。§11.1 の通信先の記録も再実施していない）。`fly billing` の今回分との突合。checkpoint と cold storage の課金サイズ。1 時間超の idle からの復帰。20〜32 GB の複数回・別の日の再現性。nbd 再マウントの有無。7 lane 同時。全 workspace の cache 容量。前回のテスト失敗の原因。日本からの操作遅延（region は `iad` のみ）。S2 の agent loop を Sprite に置く構成。
- 生データと手順は PoC の作業ディレクトリ（repo 外の一時ディレクトリで、消える）。主要な値は本節に転記した。
