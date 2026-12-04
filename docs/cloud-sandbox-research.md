# クラウド sandbox で thread/lane を動かす構想: 調査メモ（議論用）

- 取得日: **2026-12-04**（価格・仕様はすべてこの日時点。変動するので契約前に再確認すること）
- 目的: 「evorch の thread/lane をクラウド sandbox で動かす」構想の方向性をユーザーと議論するための材料。**実装・アカウント作成・費用の発生する操作は一切していない。**
- 表記: 価格は特記なき限り USD、Linux、税・転送・ログ・ディスク別。`未確認` = 材料から確認できなかった、`推測` = 材料からの推論または一般的知識（一次情報未取得）、`仮定` = 試算のために置いた前提。

## 0. 調査の限界（先に読む）

1. **第1ラウンドの調査出力（ハイパースケーラ・sandbox SaaS・先行事例・現行コード explorer 報告）は、このメモの作成環境から読み出せなかった**（指定パスのファイルが存在せず、該当ディレクトリには無関係の画像のみがあった）。本メモは、(a) 各第2ラウンドの最新出力（AWS/GCP/Azure 価格、sandbox・VM・自前ホスト、ローカル連携の先行事例）、(b) 利用実績の集計（`/var/tmp/evorch-output-1000/23/…`、`…/52/…` を実読）、(c) **このメモ作成時にリポジトリを直接読んで確認したコード上の差し込み点** に基づく。第1ラウンドでしか扱っていない可能性のある候補（Cloudflare、Vercel Sandbox の詳細、Northflank、AgentCore、OpenHands の詳細など）は表に `未確認（第1ラウンド資料未取得）` と書いた。**議論の前に第1ラウンドの内容と突き合わせて補完するのが望ましい。**
2. 材料間の矛盾・不一致は新しいラウンド（第2ラウンド）を優先し、見つけたものは各所に「矛盾」と注記した（Lambda MicroVMs の上限記述、Nitro Sandboxes の snapshot 可否など）。
3. 利用実績の集計は **自分の過去 30〜60 日の SQLite DB** から。コマンドの 29.68% が保持ポリシーで削除済みのため、ビルド時間（シナリオ C）は下限とも上限とも言えない。
4. 第三者の価格一覧（usage.ai、whichvm 等）由来の値と、公式の動的料金ページ（403 で取得不可）を検索結果越しに確認した値が混在する。表では出典を区別した。

---

## 1. 要約

### 1.1 結論（推奨 2〜3 案）

| 順位 | 案 | 概要 | 月額（30 日。計算式は §4） | 推す理由 / 主な懸念 |
|---|---|---|---:|---|
| **1** | **固定費型: 専有 or 高性能 VM を 1〜2 台常時稼働（Hetzner 等）＋ lane ごとにコンテナ/microVM を自前で切る。まずは SSH 越し** | 大型 Cargo プール（約 340 GB）を **サーバのローカル NVMe に常駐**させ、全 lane で共有。ビルドは `ShellCpuBudget`（既存）で同時数を制限 | 約 **$50〜160**（CPX42×2 = €138.98 ≈ $160、CAX31×2 ≈ $48［Arm 要検証］、旧 AX42 価格 €46.19×2 ≈ $106 + 初期費。**EUR→USD は 1.15 と仮定**） | 利用量が増えても月額が動かない。直近 5 日の平均同時 lane は約 4.8〜5.4（ピーク 20〜21）だが、使用の大半は LLM 待ちで、Cargo 処理は活動時間の約 2〜7%。300 GB 級プールの扱いが最も素直。**懸念**: 運用（障害・再配置・隔離の自前実装）、ピーク時の待ち行列、Arm 互換 |
| **2** | **従量型: Spot VM を lane ごとに起動（Azure F8s v2 / GCE c3 / EC2 c7i の Spot）。永続 EBS/PD にプールを置き snapshot から復元** | 実働中だけ起動（シナリオ A）、停止中はディスクだけ課金 | A: **$68〜180**、B: **$127〜331**、E（直近 5 日が継続）: $259〜674（最安 Azure Spot でも E は予算超過に近い） | 低利用期は最安クラス。ただし Spot 中断・起動時間（未確認）・プール復元（数百 GB）が運用の肝。中断は lane の「再開可能性」設計（既存の lane 復旧）と相性を要検証 |
| **3** | **SaaS microVM（直接サービス連携の第一段階）: Sprites / Morph / Blaxel / Daytona など snapshot・pause を持つもの** | 実装が最小で済み、体験（pause/resume・fork）が早く試せる。**PoC・低頻度用** | 8 vCPU/16 GB をフルに確保する課金のものは A でも **$360〜690**（予算超過）。**実使用量課金の Sprites は条件次第で $172〜192（推測）**、Lambda MicroVMs の baseline+burst は $170〜187（推測） | 予算に収めるには「小さい VM を既定にしてビルド時だけ増やす」か「ビルドだけ（シナリオ C）を送る」使い方に限る。スペック保証（16 GB 確保、8 vCPU 確保）が未確認のものが多い |

### 1.2 予算判定（月 $100〜200）

- **A（実働中のみ起動, 900〜1030 VM 時/月）**: 収まる = Spot 各種（Azure/GCE/EC2）、Hetzner（固定・時間課金）、Koyeb Standard（$207〜237 で境界）。収まらない = 8 vCPU/16 GB 常確保の SaaS 全般（Morph $360〜、E2B/Daytona/Blaxel $600〜、Modal/Depot $850〜）、EC2 オンデマンド（$261〜368）、CodeBuild（$1,080〜）。
- **B（高利用期, 1680〜1890 VM 時/月）**: 収まる = **固定費型**、Hetzner CAX31 時間課金（$64〜73、Arm）、Azure Spot（$127〜143）。EC2 Spot は $251〜331 で予算超過。
- **C（ビルド中のみ, 約 64 VM 時/月）**: **ほぼ全候補が収まる**（$2〜92。ただし下限値であり、実際は同期・起動・待機のオーバーヘッドが加わる）。「ビルドだけをクラウドへ出す」案なら予算上の問題は小さい。
- **D（lane 作成から最大 8 時間起動, 1086〜2007 VM 時/月）**: 固定費型、Hetzner 時間課金（CAX31 $42〜77、CPX42 €121〜224 ≈ $139〜258 の下側）、Azure Spot（$82〜152）を除き収まらない。**停止（suspend/stop）できない従量型はこの使い方を避けること。**
- **lane 存続中ずっと起動（上限なし, 約 5,024 VM 時/月）** は、どの時間課金型でも成立しない（最安の Hetzner CAX31 時間課金でも約 $194、Azure Spot で約 $380、他は更に高額）。
- 利用が直近 5 日の水準（A 相当 約 114〜129 VM 時/日 = 3,420〜3,856 VM 時/月、シナリオ E として追加）で続くなら、**固定費型以外はすべて予算を超える**（Spot で $488〜674）。**利用量が伸びる傾向にあることが、固定費型を最優先に置く最大の理由。**

### 1.3 最初に決めたいこと（議論の入り口。詳細は §8）

1. 目的は「ビルド/テストの切り出し」か、「lane まるごとの隔離実行」か（コストが 1〜2 桁変わる）。
2. 単位は thread か lane か（推奨: lane。§6.1）。
3. 認証情報は VM に置くか、ローカルの core が持ったまま代理するか（推奨: 代理。§5.4）。

---

## 2. 候補の比較

目安: Rust 大型 workspace をビルドするには 8〜16 vCPU / 16〜32 GB / 50〜100 GB（evorch 自体のビルドプールは約 340 GB、§5.2）。

### 2.1 AWS

| 候補 | 価格 | 起動の速さ | CPU/メモリ/ディスク上限 | 永続ボリューム・snapshot | ネットワーク制御 | API |
|---|---|---|---|---|---|---|
| **Lambda MicroVMs**（2026-06-22 発表、GA。ARM64、US East/West、Ireland、Tokyo） | us-east-1 ARM: CPU $0.0000276944/vCPU 秒、メモリ $0.0000036667/GB 秒。8 vCPU/16 GB = **$1.0089/時**、16/32 = $2.0179/時、1/2 = $0.1261/時。snapshot 書込 $0.0038/GB、読込 $0.00155/GB、保存 $0.08/GB 月。停止中は compute 課金なし | 未確認（suspend/resume 前提の設計。数値保証なし） | 発表ブログ: 最大 16 vCPU/32 GB RAM/**32 GB ディスク**、runtime 最大 8 時間。**矛盾**: 料金ページは一般説明で自動スケール上限 4 vCPU/8 GB、別の例では 16/32 と記述。**どのサイズを確保できるか未確認**。32 GB ディスクでは evorch の `target/` に不足し、外部 FS が必要 | suspend でメモリ+ディスク状態を保存、明示 API/ポリシーで再開。S3 Files・EFS を MicroVM からマウント可（既定無効・同一リージョン・IAM 要）。**Cargo の小ファイル/rename/ロックが S3 Files/EFS 上で許容速度かは未検証** | VPC 構成に言及あり。egress 制御の詳細は未確認 | lifecycle 制御 API あり（詳細未確認） |
| **Nitro Sandboxes**（2026-11-09 GA、追加料金なし） | sandbox 自体は無料。下層 EC2、EBS、通信、EKS 管理料は別 | 数値保証なし（未確認） | 下層 EC2 のサイズ次第（EKS Pod / ECS Task / EC2 上の軽量 VM） | EBS/EFS/S3 は利用可。**pause/resume・snapshot/restore は非対応**（EC2 ドキュメントの検索結果ベース。原文は 403 で未確認）。※第1ラウンドと矛盾する場合は本行を優先 | 下層の SG/VPC | EKS/ECS/EC2 の API |
| **Fargate** | 一次情報未取得（**推測**: 公式の x86 Linux 単価 $0.04048/vCPU 時 + $0.004445/GB 時とすれば 8/16 で約 $0.395/時） | 未確認 | 最大サイズ・エフェメラルディスク上限は未確認 | EFS/EBS 連携の可否・条件は未確認 | VPC/SG | ECS API |
| **EC2 オンデマンド/Spot** | 第三者一覧（usage.ai）。c7i.2xlarge(8/16) OD $0.357 / Spot $0.1497、c7g.2xlarge OD $0.290 / Spot $0.1749、c8g.2xlarge OD $0.319 / Spot $0.1851、c7a.2xlarge OD $0.411 / Spot $0.1661。16/32 の OD は 2xlarge の 2 倍＝**推測**（c7i.4xlarge 約 $0.714、Spot $0.2761）。東京は OD で約 +26%（c7i.2xlarge $0.4494）。gp3 100 GB = $8/月（東京 $9.6）、public IPv4 $3.65/月 | 起動数十秒〜1 分程度（**推測**。AMI 構築・プール復元は別途） | 事実上任意（8〜16+ vCPU、数百 GB EBS） | EBS（停止中も課金）、EBS snapshot、AMI | SG/NACL/VPC。egress は NAT・プロキシで制御可（**推測**） | EC2 API（成熟） |
| **CodeBuild** | Linux Large(8/16) **$0.02/ビルド分 = $1.20/時**（検索結果ベース。東京は未確認、分単位切上げ） | ビルドごとに provision（数値未確認） | Large=8 vCPU/16 GiB。ディスク上限未確認 | キャッシュ機能あり（**推測**）。対話的 lane には不向き | VPC 接続可 | CodeBuild API。**バッチ用。対話型 agent セッションには不適（推測）** |
| **AgentCore 等** | 未確認（第1ラウンド資料未取得） | 未確認 | 未確認 | 未確認 | 未確認 | 未確認 |

### 2.2 GCP / Azure

| 候補 | 価格 | 起動 | 上限 | 永続・snapshot | NW 制御 | API |
|---|---|---|---|---|---|---|
| **GCP Cloud Run Jobs**（Tier 1: Tokyo/Iowa 含む） | CPU $0.000018/vCPU 秒、メモリ $0.000002/GiB 秒。8/16 = **$0.6336/時**。無料枠 月 240,000 vCPU 秒/450,000 GiB 秒（8/16 換算で約 8 VM 時＝約 $5 引き）。最低 1 分 | 未確認 | 公式の最大値は未確認（8/16 は料金式上で計算可）。Iowa のエフェメラルディスク $0.000109589/GiB 時（Tokyo 同額かは未確認） | 永続ボリューム・snapshot は未確認 | VPC egress（未確認） | Cloud Run Admin API |
| **GCE**（第三者一覧 usage.ai、Billing Catalog 由来、2026-12-04 更新） | c3-standard-8（8/32）Iowa OD $0.4032 / Spot $0.1428、Tokyo OD $0.5178 / Spot $0.1885。n2d-standard-8 Iowa OD $0.338 / Spot $0.1879。t2d Tokyo Spot $0.1028（他と比べ極端に安く要確認） | 数十秒（推測） | 任意 | PD、snapshot（一般機能） | VPC/FW | Compute API |
| **Azure Container Apps dynamic sessions** | Dedicated プラン、E16 基盤の pool 課金。**1 session あたりの $/時は算出不可**（E16 単価未取得）。ready session も容量コストに寄与 | 未確認 | **1 session の最大サイズは未確認** | 未確認 | 未確認 | あり |
| **Azure Container Apps Sandboxes**（dynamic sessions とは別サービス） | 未確認 | 未確認 | 公式概要の検索結果に 2XL = 8 vCPU/16 GiB。寿命・ディスクは未確認 | 未確認 | 未確認 | 未確認 |
| **Azure VM**（第三者 WhichVM） | F8s v2（8/16）East US OD $0.338 / **Spot $0.0757**、Japan East OD $0.428 / Spot $0.0791。D8s v5（8/32）East US OD $0.384 / Spot $0.0811 | 数十秒（推測） | F8s v2 のローカル SSD は永続ではない | managed disk、snapshot | NSG | ARM/REST API |

### 2.3 Firecracker 系 / sandbox SaaS

8 vCPU/16 GB/50 GB 相当を目標にした時間単価。**多くは「8 vCPU が専有で確保される」ことまでは確認できていない**。

| 候補 | 価格（8/16/50GB 目安） | 起動 | 上限・注意 | 永続・snapshot | NW 制御 | API |
|---|---|---|---|---|---|---|
| **Fly Machines** | performance-8x/16 GB = **$0.3667/時**（検索結果）。volume $0.15/GB 月（50 GB = $7.5/月） | 未確認（stopped→start は高速とされるが数値は未確認） | リージョン差・volume 最低課金・egress・IP は未確認 | volume あり、snapshot あり（詳細未確認） | 未確認 | Machines API |
| **Fly Sprites**（公式製品ページを確認） | CPU 実使用 $0.0385/CPU 時、RAM 実使用 $0.021875/GB 時、hot storage $0.000683/GB 時、cold $0.000027/GB 時。**使用量課金**（確保量ではない）。8 CPU+16 GB 常時使用で $0.658/時 | 未確認 | 100 GB filesystem。**16 GB RAM の保証、最大セッション時間は未確認** | 永続 filesystem、checkpoint。「checkpoint は process/RAM を復元しない」旨の前回記述は**未再検証** | egress policy あり | HTTP API、TS/Go/Elixir/Python の例 |
| **E2B** | CPU/RAM の算術上 $0.6624/時。**Pro で 8 vCPU/16 GiB/50 GiB が注文可能かは未確認**（custom は問い合わせ） | 未確認 | 同左 | 未確認 | 未確認 | SDK |
| **Modal** | 約 $0.952/時（CPU/RAM のみ） | 未確認 | sandbox 寿命最大 24 時間。コンテナ disk 既定 512 GiB（拡張不可、保証でも永続でもない） | filesystem snapshot（差分。Volume は含まれない、保持 30 日、複数 sandbox を作成可）。memory snapshot は実験的（7 日、元 sandbox は終了、TCP は切断） | 未確認 | Python SDK 等 |
| **Daytona** | **$0.6673/時**（CPU $0.0504/vCPU 時 + RAM $0.0162/GiB 時 + disk $0.000108/GiB 時、5 GiB 無料。検索結果ベース、料金ページ 403） | 未確認 | 上限未確認 | pause（停止中は disk のみ課金）、snapshot（残存中課金） | 未確認 | あり |
| **Morph** | 公開 MCU 公式の料金例で約 **$0.40/時**（保証ではない） | 未確認 | **最大寿命、メモリ/プロセスの保持範囲、同時 fork の整合性は未確認** | instance の snapshot、snapshot から別 instance 起動、各 TTL | 未確認 | REST、Python SDK |
| **Blaxel** | RAM 課金 $0.0000115/GB 秒 → 16 GB で $0.6624/時 + volume $0.12/GB 月 → 約 **$0.6706/時**。**16 GB 構成で 8 vCPU が確保されるかは未確認** | resume 約 **25 ms**（公式記載） | 複数日実行可 | プロセスを含む snapshot（$0.20/GB 月）、idle 自動停止 | 送信先 allow-list あり、egress は料金に含む | あり。**顧客 VPC に bare-metal を置く方式あり**（OSS セルフホストではない） |
| **Namespace Devbox** | Linux M: **boost 最大 8 vCPU/16 GB**、$0.004/分 ×2 = $0.48/時 + 永続 50 GB で約 $0.4937/時 | 未確認 | **8 vCPU 専有保証とは書かれていない** | 永続データは使用量課金 | egress filtering あり | SDK/CLI |
| **Depot Sandboxes** | 8 vCPU $0.0004/秒 = **$1.44/時** + Developer $20/月（検索結果ベース） | 未確認 | disk 未確認 | snapshot 等未確認 | 未確認 | 未確認 |
| **Koyeb** | Eco 2xlarge（8/16/20 GB）$0.1152/時（**50 GB に不足**）。Standard 2xlarge（16 vCPU/16 GB/160 GB）**$0.2304/時** | 未確認 | Standard の 160 GB は永続 volume ではない。Eco は永続 volume 不可 | 再配置後の成果物保持に注意 | 未確認 | あり。長時間の対話型 agent 適合性は未検証 |
| **CodeSandbox SDK** | 第三者資料で Small(8/16) 約 $0.594〜0.60/時（現行公式で未検証） | 未確認 | 50 GB の容量・料金未確認 | hibernation・fork（報告ベース） | 未確認 | SDK |
| **Vercel Sandbox** | 料金は未確認 | 未確認 | Conductor 経由の情報: **4 vCPU/8 GB/32 GB エフェメラル NVMe、Amazon Linux 2023、us-east-1**（Rust 大型ビルドには小さい） | エフェメラル | 未確認 | あり |
| **Runloop** | 公式に CPU $0.108/CPU 時 等、合計約 $1.2843/時 | — | **第三者がサービス縮小・終了を報告、公式の現行提供状況は未確認 → 候補から外す** | — | — | — |
| **Cloudflare / Northflank** | 未確認（第1ラウンド資料未取得） | 未確認 | 未確認 | 未確認 | 未確認 | 未確認 |

### 2.4 安価 VM / 専有サーバ / 自前 microVM

| 候補 | 価格 | 起動 | 上限 | 永続・snapshot | NW 制御 | API |
|---|---|---|---|---|---|---|
| **Hetzner CPX42**（共有 AMD 8/16/320 GB、ドイツ） | **€0.1114/時、月上限 €69.49**（検索結果ベース、公式原文未取得）。税・IPv4 別 | 未確認 | 8/16/320 GB | **停止しても存在する限り課金**（一般則、要確認）。snapshot あり | FW あり（詳細未確認） | Hetzner Cloud API |
| **Hetzner CAX31**（共有 **Arm** 8/16/160 GB） | **€0.0336/時、月上限 €20.99** | 未確認 | Arm: Rust 依存・ネイティブライブラリ・CEF/ブラウザ・コンテナ image の対応確認が必須 | 同上 | 同上 | 同上 |
| **Hetzner CCX33**（専用 8/32） | **€0.2219/時、月上限 €138.49** | 未確認 | 専用 vCPU | 同上 | 同上 | 同上 |
| **Hetzner AX/オークション**（専有サーバ） | AX42（8 コア 16 スレッド/64 GB/2×512 GB NVMe）が**旧販促資料で €46.19/月 + 初期 €39。旧価格につき見積りに使えない**。オークションは個体ごと | プロビジョニングは時間〜日（推測） | 64 GB RAM/1 TB NVMe クラス | ローカル NVMe（障害に注意） | 自前（FW） | robot API（未確認） |
| **DigitalOcean Basic** | 共有 8/16/320 GiB **$0.14286/時、$96/月**、転送 6,000 GiB 込み | 未確認 | CPU 共有 | snapshot（細則未確認） | 未確認 | あり |
| **Vultr** | HP 8/16/350 GB NVMe $96/月（**第三者のみ、公式未確認**） | 未確認 | — | — | — | — |
| **OVHcloud US** | c3-16(8/16) **$0.2154/時**（約 $157/月）。2026-10 以降 Gen3 の local storage・IPv4 は別料金 | 未確認 | 50 GB を含む総額ではない | — | — | — |
| **さくらのクラウド** | 8 仮想コア/16 GB 18,480 円/月、+SSD 100 GB で 22,330 円/月（税込）。**価格表抽出が崩れており要再確認** | 未確認 | — | disk は停止中も課金 | — | あり |
| **ConoHa VPS** | 旧 8 コア/16 GB/SSD 100 GB: 26.7 円/時、上限 15,730 円/月。現行は 8 コアが 24 GB に増量の報告あり。**旧構成・旧価格と断定不可** | 未確認 | — | — | — | — |
| **自前 microVM（専有サーバ上）** | サーバ代のみ（上記） | microVM は高速だが数値は自前測定が必要 | ホスト次第。**AX の 8 物理コア/16 スレッドを「8 vCPU lane 2 本を専有」とは単純に見なせない** | 自前（lane ごとの volume/snapshot） | 自前（egress firewall は回避防止まで自前実装） | 自前 |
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
| **Ona Cloud** | **2026-10-31 終了**。Codex Cloud への環境の自動移行なし。旧 customer-cloud 提供の現状は未確認 |
| **Terragon（旧クラウド）** | 終了、終了時点の OSS snapshot が公開（as-is、保守保証なし）。終了日は一次資料で特定できず。同名義の現行サイトは別製品 bb（local-first・self-hostable） |
| **Runloop** | 公式料金ページは残るが第三者がサービス縮小・終了を報告。**継続確認まで候補から除外** |
| **firecracker-containerd** | **2026-11-10 保守終了** |
| **Conductor** | クラウドは Vercel Sandbox のみ。**自前 cloud machine は未対応**（self-hosted は検討中と記載） |

---

## 3. 先行事例のまとめ

出典の欠けている欄は `未確認`。**第1ラウンドの詳細は取得できていないため、Codex Cloud / Claude Code cloud / Devin / Copilot / Cursor / OpenHands は第2ラウンドで確認できた範囲のみ。**

### 3.1 ホスト型エージェントサービス

| 製品 | 環境の作り方 | ローカル同期 | 結果の戻し方 | 料金 |
|---|---|---|---|---|
| **Codex Cloud** | タスクごとに分離 workspace。既定で最後の turn 開始/resume から最大 **7 日間 VM state を復元可能**（会話履歴の保持期間とは別）。標準の vCPU/RAM は未確認 | 基本は repo ベース。CLI の `apply` は公式 GitHub issue に言及があるが現行互換性は未検証 | PR/diff。詳細は未確認 | ChatGPT の対象プランに含まれ、枠・追加 credit。Plus $20/月、Pro は複数 tier。API key は別課金 |
| **Claude Code cloud（on the web）** | Anthropic 管理 VM。vCPU/RAM 未確認 | ローカル bundle 経路がある（内部形式の詳細は未確認） | ブランチ/PR 等（詳細未確認） | Pro $20、Max $100、Ultra $200/月。**Claude の利用枠を共有し、並列実行は枠を早く消費** |
| **Devin** | 管理 VM（vCPU/RAM 未確認） | 未確認 | PR 等（未確認） | Free、Pro $20、Max $200、Teams $80/月（shared prepaid credits）、Enterprise は ACU 契約 |
| **GitHub Copilot coding agent** | GitHub Actions 上。Actions の standard/larger/self-hosted で異なる | repo ベース | PR | 個人プランは **AI Credits**（1 credit = $0.01。Pro $10 で 1,500、Pro+ $39 で 7,000、Max $100 で 20,000）。legacy premium-request が残る契約あり。Actions compute は別 |
| **Cursor Cloud Agents** | 管理 VM。self-hosted machines の提供あり（詳細未確認） | 未確認 | 未確認 | Premium $30/月以上が対象。第三者モデルは別条件 |
| **OpenHands** | OSS、Cloud、Enterprise。remote runtime API は別料金。deployment/runtime で異なる | 未確認 | 未確認 | 現行額は未確認 |
| **Jules** | クラウド VM（過去の changelog ではディスク 20 GB） | GitHub 経由 | PR | **終了予定**（§2.5） |

### 3.2 ローカルとクラウドの橋渡し（evorch への示唆が大きい）

| 製品 | 環境の作り方 | ローカル同期 | 結果の戻し方 | 料金・自前基盤 |
|---|---|---|---|---|
| **Amp Orbs** | task/thread ごとの orb、snapshot、休止・再開 | **`amp sync`**: 未 push commit を orb から直接取得、orb 側の未コミット変更もコピー。追従モードはローカルが clean 必須、終了で元の状態に戻す。`--apply` は 1 回だけ持ち帰る。linked worktree で同一 branch が使えない場合は detached checkout | ローカル checkout への反映 | **Self-hosted Orbs**（`spawn/pause/delete`、任意で snapshot）。**agent loop と推論は Amp 側**＝ソースのディスクが自社内でも内容は外に出る |
| **Coder** | Terraform template で workspace、devcontainer 対応 | Coder Desktop は**双方向ファイル同期**、SSH/IDE 接続 | workspace 内で git | 自社インフラに展開可。Coder Agents（AI）は agent loop が control plane 側 |
| **DevPod** | devcontainer、provider ごとの VM/container（AWS、SSH 等） | **ローカルフォルダを remote に同期して開始**（開始時のみ。継続双方向は未確認）、Git 資格情報転送あり | 未確認 | OSS |
| **Warp Cloud Agents** | image・repo・setup を environment に定義。hosted または自社基盤（managed worker / unmanaged） | local/cloud **handoff**（差分転送の仕組みは未確認） | branch、PR、report、transcript | 未確認 |
| **Sculptor** | desktop + worktree。remote/container backend は**実験的**（UI が起動したコマンドの stdout から接続 URL を得る） | ローカル worktree/branch | merge または PR | OSS。remote の同期・provisioning は提供しない |
| **container-use**（Dagger） | 環境ごとに **branch → worktree → container** | ローカル Git remote/worktree | `cu merge`（履歴保持）、`cu apply`。**Git notes** に container 状態と操作ログを記録 | OSS。任意クラウドへの自動オフロードは未確認 |
| **Conductor** | ローカル worktree または Vercel Sandbox（4/8/32 GB） | 未コミット転送は未確認 | 未確認 | cloud は Pro 以上、追加 compute 料金なし（将来従量予定）。自前 cloud 未対応 |
| **Terragon OSS** | agent ごとに sandbox + repository copy | `terry` CLI によるローカル takeover | branch/checkpoint/PR | as-is の OSS snapshot |
| **Factory Droid / Charlie / Kiro / VibeKit** | Factory: local/cloud。Charlie: isolated devbox と親子 task。Kiro: Git repo を remote sandbox に clone。VibeKit: Docker/各 sandbox provider の SDK | いずれも未コミット同期の詳細は未確認 | GitHub 経由（commit/branch/PR）が中心 | Factory: Free は BYO inference、有料は managed。その他未確認 |

**設計上の学び**

1. **Git を成果物・履歴プロトコルにする**（container-use、Terragon）: 戻し方が branch/commit なら競合管理が Git に寄る。
2. **「一時ミラー」と「一回適用」を分ける**（Amp）: 追従は ローカルが clean の間だけ、一回適用は取り込み先を明示。
3. **provider 契約は `spawn / pause / resume / delete` が最小、snapshot は任意能力**（Amp Self-hosted）。
4. **推論・ログの送信先を別途表示**する（Amp: 自社基盤でも agent loop は外）。
5. 「接続（remote control）」「移動（offload）」「handoff（会話・コード・プロセスのうち何を引き継ぐか）」は別操作として UI で分ける。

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
| **E**（追加） | 直近 5 日の水準が続く場合（②の基本/補間） | 113.99〜128.55 | **3420〜3856**（= 5 日合計 ÷5 ×30。②の日別値 126.18+120.00+97.97+133.07+92.72=569.94 など） |
| 参考 | lane 作成から最終活動まで（上限なし） | 167.45（14 日 224.99） | 約 5,024（時間課金型では成立しない） |

### 4.3 計算式・前提

- 月額 = **VM 時/月 × 時間単価**（8 vCPU/16 GB 相当を各 lane に確保する**仮定**。実際の lane はビルド時以外ほぼアイドルなので、サイズを小さくできる候補では下がる）。
- 時間単価は §2 の値（Lambda $1.0089、EC2 c7g OD $0.29 など）。秒課金・最低課金（Cloud Run 最低 1 分、CodeBuild 分切上げ、Hetzner 時間課金）の丸めは**含めない**。
- ディスク・snapshot・転送・IP は別（§4.5）。無料枠（Cloud Run の約 $5）も控除せず。
- ユーザーの月額は、為替を **1 EUR = 1.15 USD（仮定）** で換算。

### 4.4 候補ごとの月額（compute のみ、USD）

| 候補（時間単価） | A | B | C | D | E | 判定（$100〜200） |
|---|---:|---:|---:|---:|---:|---|
| **Azure F8s v2 Spot**（$0.0757） | 68–78 | 127–143 | 5 | 82–152 | 259–292 | A/B/D は収まる。E も約 $260〜290 で超過 |
| **GCE c3-standard-8 Spot** Iowa（$0.1428） | 129–147 | 240–270 | 9 | 155–287 | 488–551 | A のみ収まる |
| **EC2 c7i.2xlarge Spot**（$0.1497） | 135–154 | 251–283 | 10 | 163–300 | 512–577 | A のみ |
| EC2 c7g.2xlarge Spot（$0.1749） | 157–180 | 294–331 | 11 | 190–351 | 598–674 | A のみ |
| **Hetzner CAX31 時間課金**（€0.0336→$0.0386） | 35–40 | 64–73 | 2 | 42–77 | 133–149 | **全シナリオで収まる（Arm 要検証）** |
| **Hetzner CPX42 時間課金**（€0.1114） | €100–115（≈ $115–132） | €187–211（≈ $215–243） | €7 | €121–224 | €381–430 | A は収まる。B 以降は固定費型の方が安い |
| Hetzner CCX33 時間課金（€0.2219） | €200–229 | €373–419 | €14 | €241–445 | €759–856 | A も境界超過 |
| Azure F8s v2 OD（$0.338） | 304–348 | 568–639 | 22 | 367–678 | 1,156–1,303 | 超過 |
| EC2 c7g.2xlarge OD（$0.29） | 261–299 | 487–548 | 19 | 315–582 | 992–1,118 | 超過 |
| EC2 c7i.2xlarge OD（$0.357） | 321–368 | 600–675 | 23 | 388–716 | 1,221–1,377 | 超過 |
| GCE c3-standard-8 OD Iowa（$0.4032） | 363–415 | 677–762 | 26 | 438–809 | 1,379–1,555 | 超過 |
| Koyeb Standard 2xlarge（$0.2304、16 vCPU/16 GB/160 GB） | 207–237 | 387–435 | 15 | 250–462 | 788–888 | A で境界（適合性未検証） |
| Fly performance-8x（$0.3667） | 330–378 | 616–693 | 23 | 398–736 | 1,254–1,414 | 超過 |
| Fargate 8/16（**推測**$0.395） | 356–407 | 664–747 | 25 | 429–793 | 1,351–1,523 | 超過 |
| Morph（約 $0.40） | 360–412 | 672–756 | 26 | 434–803 | 1,368–1,542 | 超過（スペック保証なし） |
| Namespace Devbox（$0.4937、boost 8） | 444–509 | 829–933 | 32 | 536–991 | 1,688–1,904 | 超過 |
| Lambda MicroVMs 4/8（$0.5045） | 454–520 | 848–954 | 32 | 548–1,013 | 1,725–1,945 | 超過 |
| GCP Cloud Run Jobs 8/16（$0.6336） | 570–653 | 1,064–1,198 | 41 | 688–1,272 | 2,167–2,443 | 超過 |
| CodeSandbox（約 $0.60） | 540–618 | 1,008–1,134 | 38 | 652–1,204 | 2,052–2,314 | 超過 |
| Sprites（8CPU+16GB を常時使用と仮定 $0.658） | 592–678 | 1,105–1,244 | 42 | 715–1,321 | 2,250–2,537 | 上限値（下記 4.6） |
| E2B（$0.6624） | 596–682 | 1,113–1,252 | 42 | 719–1,329 | 2,265–2,554 | 超過 |
| Daytona（$0.6673） | 601–687 | 1,121–1,261 | 43 | 725–1,339 | 2,282–2,573 | 超過 |
| Blaxel（$0.6706） | 604–691 | 1,127–1,267 | 43 | 728–1,346 | 2,293–2,586 | 超過 |
| Modal（$0.952） | 857–981 | 1,599–1,799 | 61 | 1,034–1,911 | 3,256–3,671 | 超過 |
| Lambda MicroVMs 8/16（$1.0089） | 908–1,039 | 1,695–1,907 | 65 | 1,096–2,025 | 3,450–3,890 | 超過 |
| CodeBuild Large（$1.20） | 1,080–1,236 | 2,016–2,268 | 77 | 1,303–2,408 | 4,104–4,627 | A〜E 超過。**C（ビルドのみ）なら $77** |
| Depot（$1.44） | 1,296–1,483 | 2,419–2,722 | 92 | 1,564–2,890 | 4,925–5,553 | 超過（+$20/月プラン） |
| DigitalOcean Basic（$0.14286、CPU 共有） | 129–147 | 240–270 | 9 | 155–287 | 489–551 | A のみ。月上限 $96/台 |
| OVHcloud c3-16（$0.2154、storage 別） | 194–222 | 362–407 | 14 | 234–432 | 737–831 | 境界〜超過 |

（Hetzner CAX31 の USD は €×1.15 の仮定。他は表の時間単価 × VM 時/月。端数は四捨五入。）

### 4.5 ストレージ・snapshot・転送・最低料金（入れられる範囲）

- **lane の平均同時存在数**（停止中のディスク保持量の目安）: 167.45 VM 時/日 ÷ 24 = **約 7.0 lane**（close 時刻でなく最終活動までなので過大評価の可能性）。
- **EC2 EBS gp3**: 100 GB = $8.00/月（東京 $9.60）。7 lane 分を保持なら 7×$8 = **約 $56/月**（50 GB なら約 $28）。snapshot 単価は材料に無く未確認。
- **Lambda MicroVMs snapshot**: suspend 書込 $0.0038/GB、resume 読込 $0.00155/GB、保存 $0.08/GB 月。16 GB の 1 サイクルは $0.0608 + $0.0248 = **$0.0856**。サイクル数が不明（仮に 1,030 回/月なら約 $88）、保存は 7 lane×32 GB×$0.08 ≒ $17.9/月。イメージ保存は最低 1 週間。
- **Fly volume**: $0.15/GB 月（50 GB = $7.5/月、7 lane で約 $52）。**Sprites**: hot $0.000683/GB 時、cold $0.000027/GB 時（50 GB の cold は約 $1/月、7 lane で約 $7）。
- **Blaxel**: volume $0.12/GB 月（50 GB で $6/月）、snapshot $0.20/GB 月、egress 込み。
- **Hetzner**: 停止中も課金（存在する限り）。IPv4・転送は別。
- **EC2**: public IPv4 $3.65/月/個。NAT・egress は別（未試算）。
- **転送**: 同期（§5）で数百 MB〜数 GB/lane を送る場合の egress 課金は未試算。

### 4.6 実使用量課金・baseline+burst の例（推測）

- **Sprites（使用量課金）**: CPU 平均使用 0.8 vCPU（10%）、RAM 使用 4 GB、hot storage 50 GB なら 0.8×0.0385 + 4×0.021875 + 50×0.000683 = **$0.1525/時**。A: 137〜157、これにビルド burst（C の 64 時間 × (7.2×0.0385 + 12×0.021875 = $0.54/時) = $35）を足して **$172〜192**。B は $291〜323。**16 GB RAM の利用保証が未確認のため推測。**
- **Lambda MicroVMs baseline 1 vCPU/2 GB + burst**: baseline $0.1261/時 × 900〜1030 = $113〜130、burst 64 時間 × (1.0089−0.1261 = $0.883/時) = $57 → **$170〜187**（B: $269〜295）。**burst 課金の細則（「ベースラインを超える使用量はその使用時間分」）に依存し、自動スケール上限の矛盾が未解消。**

### 4.7 固定費型（Hetzner 等）と同時数の収容

需要の整理: **平均同時 1.25〜1.43、直近 5 日は 4.8〜5.4、分単位ピーク 20〜21（12-02）**。Cargo 処理は活動時間の約 2〜7%（欠損下限）なので、同時にビルドが重なる期待値は直近でも約 0.3〜0.4 本（5.4 lane × 6.5%。推測）。**ピークに合わせて「20 lane × 8 vCPU = 160 vCPU」を常時確保する必要はない。**

| 構成 | 月額 | 収容の考え方 | 懸念 |
|---|---:|---|---|
| Hetzner CPX42 ×1（8/16/320 GB） | €69.49 ≈ **$80** | lane = コンテナ/microVM、CPU は共有、ビルドは `ShellCpuBudget` で直列〜2 並列 | RAM 16 GB は 20 lane のピークに不足（推測）。平均 1.4〜5 lane なら可 |
| **Hetzner CPX42 ×2** | €138.98 ≈ **$160** | 2 台で分散、片系障害時は残りで縮退 | プール（340 GB）を 2 台に持つとディスク二重 |
| Hetzner CCX33 ×1（専用 8/32） | €138.49 ≈ **$159** | 専用 vCPU、RAM 32 GB | ディスク容量はプランの表で再確認 |
| Hetzner CAX31 ×2（Arm 8/16/160 GB） | €41.98 ≈ **$48** | 最安 | **Arm 互換未検証**、160 GB ではプール不足（要トリミング） |
| Hetzner AX（専有、64 GB/2×512 GB NVMe） | **現行価格未確認**（旧 €46.19/月 + €39） | 1 台でプール常駐＋多数 lane。8 コア 16 スレッドは「8 vCPU lane ×2 専有」ではない | 旧価格で試算不可、オークションは個体差、HW 障害時の復旧 |
| **1 台固定 + 超過分のみ時間課金 VM** | €69.49 + 超過 VM 時 × €0.1114 | 上限を超えた lane だけ一時 VM | 超過時間は本メモの集計では未算出（`同時 lane 数 − 容量` の分単位集計が追加で必要） |

**固定費型の方針**: 平均が低い時期は割高に見えるが、利用が E（直近 5 日の水準）まで伸びると月 $160 で収まり、従量型（Spot 最安でも $259〜674）を下回る。

---

## 5. ローカル同期に必要なもの

### 5.1 Nix dev shell（flake・LIBCLANG/CEF・cargo fork）

- ビルド環境は Nix dev shell が前提（`docs/development.md`）。cargo は `turtton/cargo` fork（`turtton.5` 以上、共有 pool の GC 競合修正が必要）。`LIBCLANG_PATH`、`CEF_PATH`、`LD_LIBRARY_PATH` は dev shell が設定する（sandbox は継承しないので `sandbox-build` skill 経由で明示）。
- クラウド側の選択肢: (a) **flake.lock を固定した VM image/snapshot に Nix store を焼き込む**（lane 起動 = snapshot 復元）、(b) 起動時に `nix develop` を実行して substituter から取得（初回は遅い）、(c) 自前 binary cache を置く（Cachix 等。**費用・認証は未調査**）。CEF 配布物は別途取得（`scripts/setup-cef.sh`）。
- **Nix をサポートする製品は第2ラウンドでは確認できなかった**（汎用 VM に Nix を入れられることと製品サポートは別）。**VM 型（固定費型・Spot）は Nix 導入の自由度が高い。microVM SaaS はカスタム image の可否を要確認。**
- アーキテクチャ: Arm（Lambda MicroVMs、CAX、Graviton）を使う場合は Nix 全体と CEF が aarch64 で動くか未検証。

### 5.2 cargo の共有ビルドプール（約 340 GB）

実測の前提: `~/.cargo/targets` は約 **348 GiB**（evorch-a24028d2 が **303 GiB**、shared-deps **36 GiB**。`du` は前任 worker による）。これは**過去の全 worktree/コミットの累積**で、1 つの commit のビルドに必要な作業集合はこれより大幅に小さい（**推測**。実測が必要）。

fork は `CARGO_TARGET_DIR` を無視し、`~/.cargo/targets/<workspace>-<hash>/` に中間成果物、`shared-deps/` に依存を置き、内容キーで worktree 間共有する。新 worktree でも (1) コンパイル時パス env を使うユニット、(2) mtime フォールバックのファイルは再ビルドされる（`docs/development.md`）。

| 選択肢 | 概要 | 長所 | 短所 |
|---|---|---|---|
| **A. サーバ常駐プール（固定費型）** | 専有/大 VM のローカル NVMe にプールを持ち、全 lane が read-write で共有 | 一番単純、cold start なし | サーバ 1 台に依存、並行 GC の整合（`turtton.5` 以上） |
| **B. プール snapshot から復元** | EBS/PD snapshot（lazy load）、または SaaS snapshot に焼く | lane 起動が均一 | 340 GB の lazy 復元は初回遅い（**未測定**）。snapshot 保管料。古い GC 対象の肥大 |
| **C. 作業集合だけを golden snapshot に** | main の最新 commit 1 つ分のビルドを済ませた image を定期更新 | 小さく速い。差分だけ再ビルド | 更新ジョブの運用。mtime/パス env で再ビルドされる分は残る |
| **D. sccache + remote cache（S3/GCS 等）** | `upstream-cargo` shell が前提。 | 追加サーバ不要 | **fork の shell は sccache を使わない**。**sccache は workspace crate・proc-macro・build script をキャッシュしない**（`docs/development.md`）＝大型 workspace で効きにくい。cache 10 GiB 既定 |
| **E. ビルド結果のみ持ち出す（binary artifact）** | CI 型：ビルド・テストをリモート専用 runner で行い、結果だけ戻す | プール不要 | lane の対話性が下がる。CodeBuild などはこの用途（C シナリオ） |
| **F. 外部 FS（EFS/S3 Files）上に target** | Lambda MicroVMs の 32 GB 制限回避 | 容量を稼げる | **小ファイル・rename・ロックでの性能が未検証**。cargo の incremental との相性が不明 |

**推奨（暫定）**: 固定費型は A、従量型は C（定期更新の golden snapshot）＋ B。F は実測してから。プールの定期トリミング（fork の GC）も併用。

### 5.3 git worktree と未 push/未コミット変更の転送

evorch の lane は **worktree/branch を brief の `workspace` に宣言**する（`crates/runtime/src/meta/lanes.rs:487`）。worktree の作成自体は agent/skill（`worktree-pr`）が行い、runtime は作成・削除をしない（`crates/runtime/src/lane_close.rs:7` は「worktree を削除しない」と明記）。GUI は thread の `active_root`（ローカルパス）をそのまま開く（`crates/gui/src/core_client/local/context.rs:60-100`。ローカルに無い worktree は欠落扱い）。**リモート実行ではこのパス前提が崩れる。**

| 方式 | 何を運ぶか | 長所 | 短所 |
|---|---|---|---|
| **git bundle** | 基準 commit からの未 push commit | 履歴を保ったまま 1 ファイル、PR 前でも可 | 未コミット変更・untracked は別途 |
| **push to remote（専用 ref/branch）** | commit、`.git` 全体 | 標準的、リモートから fetch 可 | GitHub への push 権限を VM/ローカルに要する。公開範囲に注意（private repo） |
| **patch/diff（`git diff` + untracked）** | 未コミット変更 | 小さい、内容を UI に表示しやすい | バイナリ・symlink・権限・LFS・submodule の扱い |
| **rsync / mutagen** | working tree 全体 | ignored も運べる。mutagen は継続同期（`two-way-safe`、競合は記録） | **`.git`・`target/`・secret・symlink の除外規則が必要**。双方向は競合が増える |
| **ワークツリーごと VM 内で clone（GitHub から）** | 基準 commit のみ | 最もシンプル | 未 push/未コミットは持ち込めない |

**推奨（暫定）**: 入力は「基準 commit + 未 push commit（bundle または専用 ref）+ 未コミット差分（patch）」の **片方向 snapshot**、出力は「commit 群（fetch）+ working-tree diff」。**常時双方向同期を既定にしない**（Amp 型の追従は後付けのオプション）。Amp の学び: 追従中にローカル編集しない、linked worktree で同一 branch が使えなければ detached、複数 repo は主 repo のみ。**未コミット/untracked/ignored/submodule/LFS の転送範囲は各製品で未確認**なので、evorch 側で明示ルールを定義する。

### 5.4 認証情報

| 対象 | 場所の選択肢 | 推奨と理由 |
|---|---|---|
| **provider 認証（Claude/OpenAI 等）** | (a) VM に置く、(b) **ローカル core が保持し、VM は proxy 経由で使う** | **(b) を推奨**。evorch には既に、ネットワーク無し・Unix socket の egress relay（allow-list 付き CONNECT のみ）で推論子プロセスを動かす設計がある（`crates/sandbox/src/egress.rs`、`inference.rs`: 資格情報は環境変数で渡し argv に出さない、ADR 0048）。同型の思想で、リモート側は資格情報を持たず、ローカルの core が呼ぶのが最も漏洩面が小さい。(a) は **サブスクリプション OAuth トークンを第三者クラウドに置くことの規約適合は未確認** |
| **gh（GitHub）** | リポジトリ限定の短命トークン（fine-grained PAT / GitHub App installation token）を VM に注入、または VM から push させずローカルへ fetch | **最小権限・短命**。push はローカルが行う方式なら VM に GitHub 資格情報は不要 |
| **署名鍵（GPG）** | VM に置かない。(a) VM は未署名 commit を作り、**ローカルへ取り込む際に再署名**（`rebase --exec 'git commit --amend -S'` 等）、(b) gpg-agent の extra socket 転送、(c) GitHub API 経由の web-flow 署名 | **(a) を推奨**（AGENTS.md は「署名つき・GitHub で verified」を要求。署名鍵を VM に置く必要がない。再署名は commit SHA が変わる点に注意） |
| **sandbox 内の network 制御** | 既存の `NetworkPolicy`/egress の方針をリモートでも維持 | リモート VM は**既定 deny + allow-list**（SaaS の egress policy を使うか、VM 側 FW）。**通信先の表示**（どの provider/ログがどこへ行くか）を UI に出す |

注: provider の `anthropic-subscription` は Claude Agent SDK バックエンド経由（ADR 0048）。リモート core 化する場合は SDK 子プロセスと egress relay もリモートに置く設計が要る。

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
| リスク | — | lane 内の複数 run/subagent が 1 つの VM を共有する設計が必要 |

**推奨**: **lane を実行環境の単位**にする（`execution_target: local | remote` を lane の属性に）。thread の会話履歴・DB・認証はローカルに残し、**実行（shell/ファイル/ビルド）だけを lane 単位でリモート**へ。project root を使う thread は当面ローカルのまま。

### 6.2 UI の案

1. **起動時に「何を送るか」を見せる（manifest プレビュー）**: 基準 commit SHA、未 push commit 数、未コミット変更のファイル一覧とサイズ、除外されるもの（`.env`、secret パターン、`target/`、巨大ファイル）、使う環境（image/snapshot の ID と作成日）、リージョン、egress 許可先、**VM に置かれる資格情報の一覧**、見積り（想定 $/時と上限）。ユーザーが項目を外せて、承認して初めて送信。
2. **環境ビルドと snapshot**: 「環境ビルド」は lane と独立の操作（ビルド済み golden image/snapshot を作る）として見せ、各 lane は snapshot から開始（起動 = 復元）。snapshot の更新日・flake.lock ハッシュ・どの commit のビルド済みかを表示し、古い場合は警告。
3. **結果の戻し方（選択式）**: (a) **branch/PR**（push して PR）、(b) **patch**（ローカルで確認して適用）、(c) **ローカル worktree 適用**（Amp の `--apply` 型。取り込み先が clean か検査、衝突時は停止）、(d) 追従ミラー（任意・後付け）。signed commit の要件があるため、取り込み時の再署名を一操作として提供。
4. **コスト表示**: lane ごとに 起動中時間（VM 時）× 時間単価 + ストレージ + snapshot、月累計と予算（$100〜200）に対する進捗、停止忘れ警告（idle 継続の自動停止）。固定費型では「稼働率」と「同時 lane/容量」を表示。
5. **状態の見せ方**: lane の実行場所（Local/Remote）、provider、起動状態（building/running/paused）、同期の方向（in/out）、**推論・ログの送信先**（Amp の教訓）。
6. **キャッシュ契約**: リモート有無でツールのカタログ・スキーマ・順序を変えない（`AGENTS.md` の Cache correctness gate）。差し込みは**ツール定義を増やさず既存ツールの実行経路の下**で行う。

### 6.3 現行コードの差し込み候補（3 つ）

| # | 境界 | 根拠ファイル | 内容 | 長所 | 短所 |
|---|---|---|---|---|---|
| **1** | **コマンド起動境界** | `crates/sandbox/src/exec.rs:119`（`trait Sandbox { fn wrap(&self, CommandSpec) -> WrappedCommand }`）、`crates/tools/src/tools/shell.rs:547`（shell が `wrap` → `preflight` → `jobs.start`）、`crates/tools/src/tools/git_diff.rs:107`、`crates/tools/src/post_edit.rs:507`、`crates/runtime/src/runtime.rs:360`（`trait SandboxFactory::build(policy, mounts)`）、実装は `crates/runtime/src/network.rs:70-95`、呼び出しは `crates/runtime/src/agent_loop.rs:~839` | `RemoteSandbox`（`wrap` が `ssh host -- …` や SaaS の exec を表す `WrappedCommand` に包む）を `SandboxFactory` が lane に応じて返す | 変更が小さく、ガード・PTY・ledger の既存経路（`WrappedCommand::to_owned_command`、process-guard）を再利用。**シナリオ C（ビルド切り出し）に最適** | **ファイル系ツール（read/write/edit/grep/apply_patch）はホスト FS を直接見る**ため、シェルだけリモートだとツール間でファイルの不一致が起きる。リモート FS マウント（sshfs 等）または同期が要る |
| **2** | **ツール実行境界** | `crates/tools/src/tool.rs:98`（`trait Tool`）、`crates/tools/src/executor.rs`、`crates/runtime/src/runtime.rs` の `configured_executor`（`agent_loop.rs` から呼ばれる）、`crates/tools/src/file_scope.rs`/`patch_fs.rs`、`crates/sandbox/src/boundary.rs`（`WorkspaceMounts` の root/ro/rw/scratch/allowed を表現） | 標準ツール群（shell・read・write・edit・grep・apply_patch・git_diff）を**リモートの tool agent に RPC**。承認・path scope・出力 bounded（`output.rs`）はローカルで判断し、実処理だけリモート | ファイルとシェルが**同じ場所**を見る。lane 単位の一貫性が高い | 実装が大きい。path scope・approval・LSP・browser・post_edit の再定義が必要。ツールの名前・スキーマを変えないこと（cache gate） |
| **3** | **thread/run 実行境界（core ごとリモート）** | `crates/workbench-client/src/transport.rs:38`（`trait Transport`、実装は `UnixTransport` のみ）、`crates/core-launcher/src/lib.rs`（**ローカル cold start 専用**）、`crates/evorch-core/src/main.rs`（core）、`crates/runtime/src/lanes.rs`（`recover_lanes_on_startup`、`resume_stopped_lane`）、`docs/single-core-integration.md`（単一 core 前提の記述。内容は未精読） | 新しい `Transport`（SSH 転送/WebSocket）とリモート launcher を足し、lane の run を**リモート core** で動かす | provider 呼び出しも FS もシェルも同じ場所、境界が最も素直 | **履歴 DB（SQLite）と資格情報がリモートにできる**（推論の代理ができない）。lead/Orchestrator との lane 間通信（`lane_lead`、mailbox 等）が core をまたぐ。単一 core 前提の設計と衝突する可能性（**調査未完**）。pre-v1 方針により互換層は不要だが、既存 lane の再開を壊さないこと（AGENTS.md の Compatibility policy） |

**推奨の組合せ（暫定）**: 最初は **#1**（シェルだけをリモートへ。ビルド/テストの切り出し）、lane まるごとの隔離に進む段で **#2**（ツール群のリモート化）を足す。**#3 は独自サービス化の段階で再検討。** provider 認証は #1/#2 ならローカルに残せる。

---

## 7. 段階案

| 段階 | 目的 | 内容 | 判断基準 |
|---|---|---|---|
| **0. 実測（PoC・課金なし/最小）** | 前提の確認 | 8/16 級 VM で evorch の cargo build/nextest 時間、プール復元時間、Nix 起動時間を測る。Lambda MicroVMs の 4/8 vs 16/32、S3 Files 上の Cargo、Sprites の 16 GB 保証、Nitro Sandboxes の起動時間を確認 | 実測時間が許容か、予算内か |
| **1a. 直接サービス連携: ビルド/テスト切り出し** | 一番価値が高く安い（C） | `SandboxFactory` に `RemoteSandbox`（差し込み #1）。provider は **SSH 先（固定費型サーバ）を最初の 1 つ**、次に SaaS（Sprites/Morph/Blaxel など）を 1 つ。入力は片方向 snapshot、出力は log と diff。**ローカル core は従来どおり** | 切り出しで体験が改善するか、月 $100〜200 に収まるか |
| **1b. 直接サービス連携: lane まるごと** | 隔離実行 | ツール実行境界（#2）、lane の `execution_target`、manifest プレビュー、結果の戻し方（branch/PR/patch/適用）、コスト表示 | 日次 lane 数・同時数・コスト |
| **2. provider 抽象** | 取り替え可能にする | Amp 型の `spawn/pause/resume/delete`（snapshot は任意）の provider trait。EC2 Spot、Hetzner、SaaS の 2〜3 実装。コスト台帳・停止忘れ対策 | SaaS が予算に入るか／固定費型が必要か |
| **3. 独自サービス化** | 自前基盤の提供 | 専有サーバ群 + Kata/Cloud Hypervisor/Firecracker での lane microVM、独自の API/snapshot/egress/課金/監視。必要ならリモート core（#3） | 需要・運用負荷。**firecracker-containerd は避ける**（2026-11-10 保守終了） |

pre-v1 の互換方針（内部ストレージは壊してよい）に従い、lane の実行先属性は migration を足さず、ロード失敗は他の lane をブロックしない設計にすること。

---

## 8. ユーザーと議論したい論点

1. **目的の優先順位**: (a) ビルド/テストの切り出し（C: 月数十ドル）、(b) 隔離された安全な実行、(c) 並列数の拡大（ピーク 20〜21 lane）、(d) ローカルを閉じても動かし続けたい、のどれが主目的か。
2. **予算の定義**: 月 $100〜200 は上限か目安か。利用が増えた場合（E: 3,420 VM 時/月）に従量型を許すか、固定費型に寄せるか。
3. **固定費型の許容**: Hetzner 等の専有/共有サーバの自前運用（障害・OS 更新・隔離）を引き受けるか。Arm（CAX）を許すか。
4. **単位**: lane を実行環境の単位にしてよいか。project root を使う thread はローカルのままでよいか。
5. **同期の既定**: 片方向 snapshot（commit + patch）でよいか。未コミット変更・untracked・ignored の既定（含める/除外）。secret 除外ルール。
6. **認証**: provider はローカル代理（推奨）でよいか。VM に置く場合のサブスクリプション OAuth の規約確認。GitHub 資格情報の範囲、署名は取り込み時の再署名でよいか。
7. **プール**: 340 GB のプールをどう扱うか（サーバ常駐／golden snapshot／ビルドのみ持ち出し）。古い worktree 分のトリミングを先にやるか。
8. **結果の戻し方**: branch/PR を既定にするか、patch/ローカル適用を既定にするか。追従ミラー（Amp 型）は必要か。
9. **データの所在**: ソース内容・ログがクラウドや SaaS に出ることの許容範囲。egress の allow-list をどこまで厳密にするか。
10. **SaaS の許容**: 8 vCPU/16 GB を確保できない・スペック保証のない SaaS（Sprites、Namespace Devbox、Morph、Blaxel）を、PoC として使ってよいか。
11. **リージョン**: 日本（Tokyo）か米国か。レイテンシ（対話）と料金（東京は OD で約 26% 高い）のトレードオフ。
12. **コスト表示と上限**: lane ごとの上限、月次の自動停止、停止忘れの扱い。
13. **サービス終了リスク**: SaaS の継続性（Jules・Ona Cloud・Runloop の事例）をどう評価するか。provider 抽象を早めに入れるか。
14. **実測の範囲**: 追加で測りたいもの（ピーク時の超過 VM 時、アイドル時の実使用 CPU/RAM、ビルド時間の下限の欠損補完）。

---

## 9. 出典（取得日: すべて 2026-12-04）

### 9.1 AWS
- [Lambda MicroVMs 発表（What's New）](https://aws.amazon.com/about-aws/whats-new/2026/06/aws-lambda-microvms/)
- [Lambda MicroVMs 発表ブログ](https://aws.amazon.com/blogs/aws/run-isolated-sandboxes-with-full-lifecycle-control-aws-lambda-introduces-microvms/)
- [S3 Files / EFS を VPC 外から](https://aws.amazon.com/about-aws/whats-new/2026/11/amazon-s3-files-mount-agents-outside-vpc/)
- [Lambda 料金](https://aws.amazon.com/lambda/pricing/)
- [Nitro Sandboxes 発表](https://aws.amazon.com/about-aws/whats-new/2026/11/nitro-sandboxes-eks-ecs-ec2/)
- [Nitro Sandboxes EC2 ドキュメント](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nitro-sandboxes.html)（原文 403、検索結果ベース）
- [EC2 料金](https://aws.amazon.com/ec2/pricing/)、[EBS 料金](https://aws.amazon.com/ebs/pricing/)、[VPC 料金](https://aws.amazon.com/vpc/pricing/)
- 第三者: [C7g/C8g 比較](https://instances.usage.ai/aws/ec2/compare/c7g.2xlarge-vs-c8g.2xlarge)、[C7i/C7a 比較](https://instances.usage.ai/aws/ec2/compare/c7a.2xlarge-vs-c7i.2xlarge)、[東京リージョン](https://instances.usage.ai/aws/ec2/region/ap-northeast-1/)、[c7i.4xlarge Spot](https://instances.usage.ai/aws/ec2/c7i.4xlarge/spot)、[c7g.4xlarge Spot](https://instances.usage.ai/aws/ec2/c7g.4xlarge/spot)、[c8g.4xlarge Spot](https://instances.usage.ai/aws/ec2/c8g.4xlarge/spot)、[EBS（AWS 日本語資料）](https://pages.awscloud.com/rs/112-TZM-766/images/AWS-Black-Belt_2024_Amazon-Elastic-Block-Store-Basic_1209_v1.pdf)
- [CodeBuild 料金](https://aws.amazon.com/codebuild/pricing/)、[compute types](https://docs.aws.amazon.com/codebuild/latest/userguide/build-env-ref-compute-types.html)

### 9.2 GCP / Azure
- [Cloud Run 料金](https://cloud.google.com/run/pricing)、[Spot VM 料金](https://cloud.google.com/spot-vms/pricing)
- 第三者: [GCE 東京](https://instances.usage.ai/gcp/compute/region/asia-northeast1)、[GCE Iowa](https://instances.usage.ai/gcp/compute/region/us-central1)
- [Container Apps 課金](https://learn.microsoft.com/azure/container-apps/billing)、[session pool](https://learn.microsoft.com/en-us/azure/container-apps/session-pool)、[Sandboxes 概要](https://learn.microsoft.com/en-us/azure/container-apps/sandboxes-overview)
- [Azure VM 料金](https://azure.microsoft.com/en-us/pricing/details/virtual-machines/linux/)、第三者: [D8s v5](https://whichvm.com/azure/d8s-v5)、[F8s v2](https://whichvm.com/azure/f8s-v2)

### 9.3 sandbox SaaS / VM / 自前
- [Daytona billing](https://www.daytona.io/docs/billing)（検索結果ベース）、[Runloop 料金](https://runloop.ai/pricing)、[Runloop 第三者情報](https://sandboxrouting.com/providers/runloop/)
- [CodeSandbox SDK 発表](https://codesandbox.stream/blog/codesandbox-sdk)、[第三者レビュー](https://rankagents.app/blog/codesandbox-sdk-review)
- [Blaxel 料金・仕様](https://blaxel.ai/pricing)、[Namespace 料金](https://namespace.so/pricing)、[Namespace Devbox](https://namespace.so/devbox)、[Depot Sandboxes](https://depot.dev/docs/sandboxes/overview)
- [Koyeb instances](https://www.koyeb.com/docs/reference/instances)、[Koyeb volumes](https://www.koyeb.com/docs/reference/volumes)
- [Hetzner 価格改定](https://docs.hetzner.com/general/infrastructure-and-availability/price-adjustment/)、[Hetzner cost-optimized](https://www.hetzner.com/cloud/cost-optimized/)、[general-purpose](https://www.hetzner.com/cloud/general-purpose/)、[AX 一覧](https://www.hetzner.com/dedicated-rootserver/matrix-ax/)、[サーバオークション](https://www.hetzner.com/sb/)
- [DigitalOcean](https://www.digitalocean.com/pricing/droplets)、[Vultr（第三者）](https://rackcensus.com/plans?filter%5Bdir%5D=asc&filter%5Bsort%5D=provider&page=28)、[Vultr docs](https://docs.vultr.com/product-overviews/cloud-compute)、[OVHcloud US](https://us.ovhcloud.com/public-cloud/prices/)、[OVH 価格変更](https://us.ovhcloud.com/resources/blog/public-cloud-our-prices-are-changing/)
- [さくらのクラウド サーバ](https://cloud.sakura.ad.jp/products/server/)、[ディスク](https://cloud.sakura.ad.jp/products/disk/)、[API](https://manual.sakura.ad.jp/cloud-api/1.1/)、[ConoHa PDF](https://vps.conoha.jp/pdf/surcharge_price_ja.pdf)、[ConoHa 現行](https://vps.conoha.jp/discountticket/)
- [Fly 料金](https://fly.io/pricing/)、[Fly Sprites](https://fly.io/sprites/)
- [Morph docs](https://cloud.morph.so/docs/developers)、[Morph Python SDK](https://github.com/morph-labs/morph-python-sdk)、[Morph snapshot API](https://cloud.morph.so/docs/api-reference/snapshot-instance-instance-instance-id-snapshot-post)、[E2B 料金](https://e2b.dev/pricing)
- [Modal resources](https://modal.com/docs/guide/resources)、[Modal snapshots](https://modal.com/docs/guide/sandbox-snapshots)、[Modal sandboxes](https://modal.com/docs/guide/sandboxes)
- OSS: [Firecracker](https://github.com/firecracker-microvm/firecracker)、[Kata Containers](https://github.com/kata-containers/kata-containers)、[Cloud Hypervisor](https://github.com/cloud-hypervisor/cloud-hypervisor)、[Flintlock](https://github.com/liquidmetal-dev/flintlock)、[firecracker-containerd](https://github.com/firecracker-microvm/firecracker-containerd)

### 9.4 先行事例
- [Jules 終了告知](https://jules.google/docs/changelog/2026-10-29)、[Ona 終了告知](https://ona.com/stories/ona-core-shutdown)、[Terragon OSS](https://github.com/terragon-labs/terragon-oss)、[bb](https://getbb.app/)
- [DevPod: workspace](https://devpod.sh/docs/developing-in-workspaces/create-a-workspace)、[provider](https://devpod.sh/docs/managing-providers/add-provider)、[credentials](https://devpod.sh/docs/developing-in-workspaces/credentials)
- [Coder: workspace access](https://coder.com/docs/user-guides/workspace-access/)、[templates](https://coder.com/docs/admin/templates)、[Dev Containers](https://coder.com/docs/admin/integrations/devcontainers/integration)、[Coder Agents](https://coder.com/docs/ai-coder/agents)
- [Amp Orbs](https://ampcode.com/docs/orbs)、[Self-hosted Orbs](https://ampcode.com/docs/orbs/self-hosted)
- [Warp cloud agents](https://docs.warp.dev/platform/)、[quickstart](https://docs.warp.dev/platform/quickstart/)、[remote control](https://docs.warp.dev/agents/cli-agents/remote-control/)
- [Sculptor](https://github.com/imbue-ai/sculptor)、[experimental backend](https://github.com/imbue-ai/sculptor/blob/main/docs/help/experimental/container_backend.md)
- [container-use](https://github.com/dagger/container-use/blob/main/environment/README.md)
- [Conductor cloud FAQ](https://www.conductor.build/docs/cloud/faq)、[worktrees](https://www.conductor.build/docs/concepts/git-worktrees)
- [Factory 料金](https://docs.factory.ai/pricing/individuals)、[VibeKit](https://github.com/superagent-ai/vibekit)、[VibeKit E2B](https://docs.vibekit.sh/supported-sandboxes/e2b)、[Charlie](https://charlielabs.ai/how-charlie-works/)、[Kiro](https://kiro.dev/docs/cloud-sessions/)、[Kiro config sync](https://kiro.dev/docs/web/cloud-configuration/)
- [Mutagen synchronization](https://mutagen.io/documentation/synchronization)、[SSH transport](https://mutagen.io/documentation/transports/ssh)、[ignores](https://mutagen.io/documentation/synchronization/ignores/)
- [Codex Cloud](https://help.openai.com/en/articles/20001545-using-codex-cloud)、[ChatGPT Pro tiers](https://help.openai.com/en/articles/9793128-about-chatgpt-pro-tiers)、[Claude pricing](https://claude.com/pricing)、[Claude cloud sessions](https://code.claude.com/docs/en/claude-code-on-the-web)
- [Devin self-serve](https://docs.devin.ai/admin/billing/self-serve)、[Devin billing](https://docs.devin.ai/admin/billing)
- [Copilot 個人向け課金](https://docs.github.com/en/copilot/concepts/billing-and-usage/individuals/billing)、[legacy request billing](https://docs.github.com/en/copilot/reference/copilot-billing/request-based-billing-legacy/copilot-requests)
- [Cursor models & pricing](https://cursor.com/docs/models-and-pricing)、[Cursor self-hosted](https://cursor.com/docs/cloud-agent/self-hosted)

### 9.5 社内データ・コード
- 利用実績: 自分の SQLite DB（コピー）を読み取り専用で集計した結果（lane 作成数・存続時間・実働/同時 lane・VM 時、2026-11-04〜12-03 JST）。集計 SQL は当該集計出力に全文あり。
- 共有ビルドプール: `~/.cargo/targets` 約 348 GiB（evorch-a24028d2 303 GiB、shared-deps 36 GiB、前任 worker の `du`）。
- リポジトリ内: `docs/development.md`（cargo fork・プール・sccache・CEF）、`crates/sandbox/src/exec.rs`、`crates/sandbox/src/egress.rs`、`crates/sandbox/src/inference.rs`、`crates/sandbox/src/boundary.rs`、`crates/sandbox/src/cpu_budget.rs`、`crates/tools/src/tools/shell.rs`、`crates/tools/src/tool.rs`、`crates/runtime/src/runtime.rs`、`crates/runtime/src/network.rs`、`crates/runtime/src/agent_loop.rs`、`crates/runtime/src/lanes.rs`、`crates/runtime/src/meta/lanes.rs`、`crates/runtime/src/lane_close.rs`、`crates/storage/src/lanes.rs`、`crates/workbench-client/src/transport.rs`、`crates/core-launcher/src/lib.rs`、`crates/gui/src/core_client/local/context.rs`。
