---
name: git-best-practices
description: Git操作を行う、またはGit作業を委譲する前に参照する。ブランチ・worktreeの作成、ステージング、コミット、マージ、rebase、push、PR、CI確認が対象。既存のコミットメッセージ規則とブランチ命名規則を最優先で確認・遵守し、他者の変更や履歴を保護する。
---
# Git best practices

Gitの操作前にこのskillを読み、以下を作業計画と最終確認に使う。これは汎用の安全指針であり、対象repoのワークフローを置き換えるものではない。skillの読み込み自体は、コミット・push・履歴変更などの実行許可を与えない。

## 1. 規則を先に確認する

- 作業依頼と、対象リポジトリ・ディレクトリに適用される開発規則を確認する。規則は `CONTRIBUTING.md`、開発ガイド、`AGENTS.md` などに記載されていることがある。
- コミットテンプレート、コミットメッセージの検証設定、Gitフック、ブランチ命名・保護設定を確認する。規則に正本が指定されていれば、それを確認する。
- **明示されたコミットメッセージ・ブランチ命名規則が一般的な慣習より優先される。** Conventional Commits、英語、日本語、issue番号、署名、ツール固有のブランチ接頭辞を勝手に必須と決めない。
- 最近のコミットや関連ブランチは補助的な手掛かりにする。履歴にある規則違反を前例にしてよいとは解釈しない。明文化された規則と履歴が矛盾する場合は規則を優先する。
- 意図、対象branch、命名規則、公開範囲が重要なのに判別できない場合は、状態を変更する前に一点に絞って質問する。

## 2. 現状を把握し、既存の変更を守る

必要に応じて、対象repoのcwdで読み取り専用の確認を行う。

```sh
git status --short --branch
git branch --show-current
git worktree list
git diff --stat
git diff --cached --stat
git log -12 --format=%s
```

- リポジトリ、現在のbranch、detached HEADの有無、上流、既存のstaged/unstaged/untracked変更を把握し、作業開始時の状態と自分の変更を区別する。
- 別の作業者・ユーザーの変更を消さない、巻き込まない、勝手にコミットしない。既にindexに無関係な変更がある場合は、そのままコミットせず作業の分離方法を確認する。
- 設定確認は必要なキーだけに絞る。認証情報を含む設定一覧やremote URLをログ・回答へ不用意に出さない。
- 同期が必要なら対象remote/branchを確認し、repoの方針に沿って行う。`git pull --ff-only` が失敗しても、勝手にmerge/rebaseで解消しない。

## 3. 意味のあるbranch名とworktreeを選ぶ

- リポジトリの作業方針に従い、共有ブランチへの直接作業が許可されるか、作業ブランチやレビューが必要かを確認する。worktreeは並行作業や既存変更を分離したい場合に利用する。
- **branch作成前に、名前の規則を確認して目的が伝わる名前を決める。** type、issue番号、接頭辞、区切り、文字種などの指定をすべて満たす。
- 規則がなければ短く具体的な目的名を選ぶ。例: `feat/search-pagination`、`fix/login-redirect`。これらのprefixは例であり必須規則ではない。
- `work`、`tmp`、`test`、ランダムな名前、今回の作業と関係のない名前を避ける。既存branchの横取り・改名や、他者のworktreeへの切替はしない。
- 作成前にbase branchと更新状態、同名branch/worktreeの有無を確認する。作成後もbranchとcwdを確認する。

## 4. 差分からコミットを組み立てる

1. 自分の変更をレビューし、1つの論理的な目的にまとめる。機能変更に必要なテスト・文書は含め、無関係な変更や生成物・秘密情報は含めない。
2. repoで要求されるformat、lint、テストを実行する。失敗を隠すためにフック・テストを無効化しない。
3. 対象パスを明示してstageする。並行作業や既存変更がある環境で `git add .` / `git add -A` を安易に使わない。同じファイルに他者の変更があればhunk単位で分離し、分離できなければ確認する。追跡済みファイルを全体でcommitする場合は、`git commit -S -m ... -- <path>` のようにcommit自体にもpathspecを付ける（他のstagedパスは含めないが、同じファイル内の別変更は含み得る）。
4. **最終的な `git diff --cached` 全体、`git diff --cached --check`、`git status --short` を確認する。** stage後に修正した内容や、フックが書き換えた内容も再確認する。hunk単位でstageした場合はpathspec付きcommitを避け、確認後にpathspecなしでcommitする。
5. staged差分の実際の内容からメッセージ案を作り、既存規則のチェックを通してからcommitする。

実コミット前のidentity・署名の確認:

- 対象repoで `git var GIT_AUTHOR_IDENT` と `git var GIT_COMMITTER_IDENT` を実行し、実効author/committerが意図したidentityか確認する。`git config user.email` だけでは環境変数による上書きを検出できない。明示的なauthor指定などがあれば、その影響も確認する。
- 署名設定は、鍵の値やGitHubのverified email一覧を表示せず、有無だけを確認する（例: `git config --get user.signingkey >/dev/null && echo set`）。
- `example.invalid` などのテストfixture用identityを実コミットに流用しない。identityが不明ならダミー値を設定せず、適切な設定を確認する。
- repoが署名を要求する場合は、設定された署名方式と鍵を使う。署名失敗を `--no-gpg-sign` や署名設定の無効化で迂回しない。署名を全repoで一律必須にはしない。
- 隔離環境でidentity・署名鍵・設定が見えない場合は、ホストにも存在しないと決めつけない。必要なアクセスを承認された経路で確認し、解決できなければコミットを中断して報告する。無断で設定を書き換えない。

コミットメッセージの確認項目:

- 必須のtype、scope、issue参照、言語、件名長、本文・footer、署名がrepo規則に合っているか。
- 件名は「何を変えたか」が具体的に伝わるか。`update`、`fix things`、`misc` のような曖昧な要約になっていないか。
- Conventional Commitsが要求されている場合だけ、そのtype/scope規則に従う。例: `fix(auth): preserve redirect after login`。
- 本文が必要なら、変更理由、重要な制約、検証結果を簡潔に書く。未確認のCI成功や実装していない効果を記載しない。

commit後は新しいcommitの差分・件名と残りのworking treeを確認する。フックに拒否されたら原因を修正し、`--no-verify` やフック無効化で迂回しない。

## 5. 履歴変更・統合・公開を慎重に行う

- `reset --hard`、`clean`、変更を捨てる `restore` / `checkout`、stash、amend、rebase、branch/worktree削除、force-pushは既存作業や履歴に影響する。必要性と影響を説明し、その操作が明示的に許可された範囲か確認する。都合のよい状態を作るために無断実行しない。
- 共有済みcommitを勝手に書き換えない。履歴変更が明示的に許可されても、上流・他者の更新を確認する。`--force-with-lease` も許可の代わりにはならない。
- merge、PR、共有ブランチへの直接pushの選択は作業依頼とリポジトリの規則に従う。conflictで他者の変更を一括で捨てず、解消の意図を確認して検証をやり直す。
- push前に送信先remote/branch、送るcommit、必要な検証を確認する。未依頼の公開先や意図しないbranchへpushしない。
- 作成したcommitのidentityを `git show -s --format=fuller HEAD` で確認する。署名が要求される場合は `git log -1 --format='%G? %GK'` などで署名の検証結果と鍵を確認する。これらはHEADのみの例なので、複数commitを送る場合は対象の各commitを確認する。
- `%G?` はローカルの署名検証結果であり、信頼設定や署名方式にも依存する。`G` だけを全環境共通の合格条件にせず、repoの要件と期待する鍵に照らして判断する。検証不能を成功扱いしない。
- 公開先が署名検証に対応し、repoがその確認を要求する場合は、push後に送信したcommit SHAの検証状態を確認する。ローカルの検証成功と公開先のVerified判定は別であり、同一視しない。確認できなければ未確認として報告する。
- CI確認を依頼されたら、**送ったHEAD SHAに対応するrunと必要なchecks**を確認する。起動・待機中を成功と報告せず、別SHAの成功結果を使わない。失敗を調査し、修正・再push後の該当runまで追う。

## 作業の引き継ぎと完了報告

- Git作業を他の担当者へ引き継ぐ場合は、対象リポジトリ、base branch、適用規則、既存変更、合意された作業範囲、期待する検証を伝える。
- 指針を共有したことだけで規則遵守を保証したと判断せず、成果物のbranch名、commitメッセージ、実際の差分を確認する。
- 完了時は実際のbranch/worktree、commit SHAと件名、実行した検証、merge/push/CIの状態、残る変更・懸念を報告する。未実行や未確認の項目は明記する。
