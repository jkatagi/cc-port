# cc-port

`ccport` は Claude Code の起動・プロファイル・ローカルプロキシを管理する非公式ツールです。Codex、GLM、Claude の接続経路をプロファイルで分離し、利用者が選んだ経路だけを使います。Claude Code 本体や各社サービスの公式ツールではありません。

## クイックインストール

GitHub Releases から OS・CPU に合う `ccport` を取得し、SHA-256 を照合して `~/.local/bin` に配置します。

```sh
curl -fsSL https://raw.githubusercontent.com/t3ta/cc-port/main/install.sh | bash
```

シェル設定や認証情報は変更しません。配置先が本人所有で他者が書き込めないディレクトリの場合に限り、既存の通常ファイル `ccport` を置き換えます。親ディレクトリの所有者・権限も確認します。PATH にまだ含まれていない場合は、インストーラーが追加方法を表示します。リリースタグや配置先を固定する場合は `| bash -s -- --version vX.Y.Z --install-dir "$HOME/.local/bin"` のように指定できます。`--dry-run` はダウンロード・ビルド・配置を行いません。

リリースが未公開の場合や、Linux の glibc が配布バイナリと互換でない場合は、ソースから導入してください。

```sh
git clone https://github.com/t3ta/cc-port.git && cd cc-port && ./install.sh
```

Cargo から直接導入することもできます。

```sh
cargo install --git https://github.com/t3ta/cc-port ccport-cli --locked
```

## 使い方

| 経路 | 用途とデータの流れ |
| --- | --- |
| 単独プロファイル（Codex または GLM） | Claude Code を選択した単一プロバイダーへ接続します。`launch --profile glm --direct` は GLM の公式 Anthropic 互換 endpoint に直接接続し、GLM 資格情報を Claude 子プロセスへ渡します。通常の Codex/GLM 起動はローカル proxy 経由です。 |
| バニラ Claude + `ccport mcp` | Claude Code は Anthropic に直接接続したまま、stdio MCP サーバー経由で Codex または GLM に個別の作業を委譲できます。MCP の待ち受けは stdio のみで、委譲を実行すると選択先の provider と通信します。 |
| 統合 proxy の `mixed` | Claude、Codex、GLM を含む同一セッションで `/model` による切替を可能にします。明示的な混在選択で、会話履歴やツール結果が別プロバイダーに送られる場合があります。初回確認と `allow_cross_provider = true` が必要です。 |

これらの経路は異なるデータ境界です。接続できることは各サービスの利用許可や契約適合を意味しません。下記の利用条件を確認してください。

## 必要環境

- 配布バイナリは macOS（Apple Silicon / Intel）と Linux（x86_64 / ARM64、WSL を含む）向けです。Windows ネイティブは対象外です。
- インストーラーには `bash` が必要です。リリースからの導入には `curl`、`tar`、`sha256sum` または `shasum`、ソースからの導入には Rust toolchain が必要です。
- 日常利用には Claude Code CLI と、利用するプロバイダーのアカウント／認証が必要です。

## 初回セットアップ

`ccport` が `PATH` に入ったら、設定を初期化します。インストールや初期化では認証情報を作成しません。

```sh
ccport --version
ccport profiles init
ccport profiles list
ccport doctor
```

設定は通常 `${XDG_CONFIG_HOME:-$HOME/.config}/cc-port/config.toml`、状態は `${XDG_STATE_HOME:-$HOME/.local/state}/cc-port`、Claude のプロファイル別設定は ccport 専用ディレクトリに分離されます。`CCPORT_CONFIG_FILE` などの対応環境変数は設定ファイルと CLI のヘルプを確認してください。

プロファイルと credential を設定した後、たとえば次のように利用します。

```sh
ccport auth login --provider codex
ccport auth login --provider glm --profile glm
ccport auth status
ccport models
ccport launch --profile codex
ccport launch --profile glm --direct
ccport serve --profile codex
ccport doctor --profile codex
```

認証フローは provider により異なります。GLM API key は対話入力などの対応した安全な手段で設定し、コマンド引数やシェル履歴に置かないでください。`models` と `doctor` は既定ではローカル情報だけを確認します。`models --refresh` は明示的なリモートモデル取得、`doctor --live` は選択済み provider への probe を行うため、通常と異なる通信が発生します。`serve` は前景起動の loopback 専用 proxy です。

## 接続・認証サポート

| Provider | 単独 proxy | 直接接続 | 混在 profile |
| --- | --- | --- | --- |
| Codex | 対応。`ccport` 所有認証または明示的に選択した読み取り専用ソース | 対象外 | 対応。Codex の認証と利用条件に従う |
| GLM | 対応。選択した GLM credential をローカル proxy が使用 | `launch --profile glm --direct` 対応。キーは子プロセスへ渡る | 対応。ただし Z.AI Coding Plan の利用条件を別途確認 |
| Claude | Claude Code 公式ログインを使う passthrough | バニラ Claude 接続と `ccport mcp` 委譲 | 対応。Claude への passthrough を含む |

`ccport auth` は ccport が所有する認証の管理用です。`source = "auto"`（既定）は macOS・Linux ともに `source = "file"` と同じです。`${XDG_STATE_HOME:-$HOME/.local/state}/cc-port/credentials/` に、ディレクトリ `0700`、認証ファイル `0600` の権限で保存します。macOS の Keychain を使う場合は、該当する `[credentials.*]` に `source = "keychain"` を明示してください。以前 `auto` で Keychain に保存した認証情報は自動移行しません。既存の認証情報を使い続けるには `keychain` を明示し、ファイルストアに切り替える場合は `ccport auth login` で認証し直してください。

`ccport auth` は Claude のサブスクリプションログインを複製・取得しません。外部の Codex/OpenCode 認証情報は、対応する `source` を利用者が明示したときに限り、読み取り専用で利用します。

## MCP による委譲

Claude Code から `ccport mcp` を stdio MCP サーバーとして登録します。

```sh
claude mcp add --scope user ccport -- ccport mcp
```

サーバーは `ccport_delegate` ツールを提供します。`profile` は `codex` または `glm` などの単独 profile を明示し、`mixed` は指定できません。`prompt` は必須です。任意の `direct` は GLM 専用、`model` は任意、`cwd` は絶対パスで MCP プロセス起動ディレクトリ配下の実ディレクトリに限ります。返された `session_id` を使って再開する場合は、同じ MCP プロセス内で、同じ profile と cwd の組合せに限られます。

この経路は対話プロンプトなしで委譲を実行しますが、Claude Code の通常のツール権限制約を維持します。Claude の実行ファイルは委譲先の `cwd` ではなく、MCP サーバーの起動環境を基準に決定し、子の `PATH` からは相対パスを除きます。親プロセスの任意の環境変数、設定済みの MCP サーバー、ユーザー定義のフックは子へ引き継ぎません。Unix では呼び出し終了時に委譲用のプロセスグループを停止しますが、これは OS サンドボックスではありません。MCP 応答に生のストリームやエラーは含めません。ツールで扱うプロンプトとファイルを選択したプロバイダーへ送信してよいことを確認してください。

## カスタムエージェント定義スキル（`ccport-agents`）

`ccport-agents` は、ccport のプロファイルとモデル割り当てを確認し、Claude Code のカスタムエージェント定義を作成するスキルです。バンドル内容の確認と配置は次のコマンドで行います。

```sh
ccport skills list
ccport skills show ccport-agents
ccport skills install ccport-agents --scope project
```

インストール先は用途に応じて選びます。既定の `project` は現在のプロジェクトの `.claude/skills/`、`user` は `${CCPORT_SHARE_BASE:-$HOME/.claude}/skills/`、`profile` は選択したプロファイルの隔離設定ディレクトリ内の `skills/` です。`profile` で `--profile` を省略すると、CLI の通常のプロファイル選択が適用されます。

```sh
ccport skills install ccport-agents --scope user
ccport skills install ccport-agents --scope profile --profile codex
```

既存の同名 `SKILL.md` は通常拒否されます。内容を確認し、置き換える意図がある場合に限り、明示的に `--force` を付けてください。

```sh
ccport skills install ccport-agents --scope project --force
```

インストール後、Claude Code で `/ccport-agents` を呼び出します。スキルの配置スコープは**スキル**の配置先であり、作成するエージェント定義の配置先とは別です。スキル導入後に認識されない場合は、新しい Claude Code セッションを開始して確認してください。

スキルはまず `ccport profiles show <profile> --json`、`ccport models --profile <profile> --json`、`ccport doctor --profile <profile> --json` でローカル状態を確認します。これらはオフライン確認です。`mixed` では `fable` / `opus` / `sonnet` / `haiku` の4スロット割り当てをもとにエージェントを設計します。各スロットは任意のモデル名ではなく、Claude Code の組み込みモデルスロットです。

通常の Claude Code のプロジェクト定義は `<project>/.claude/agents/<name>.md`、ユーザー共通定義は `~/.claude/agents/<name>.md` に置けます。一方、ccport の managed launch は隔離設定を使い、project settings sources を無効にする場合があるため、プロジェクト agents が読み込まれるとは限りません。管理起動で確実に読み込ませる既定ルートは `ccport profiles show` で確認したプロファイル隔離設定ディレクトリ内の `agents/<name>.md` です。共有元の user agents を使う場合は、必要な定義だけを選択共有し、読み込みを確認してください。定義の配置・変更後は新しい Claude Code セッションまたは managed launch で再読込を確認します。

バニラ Claude を直接接続したまま `ccport mcp` の `ccport_delegate` を使う場合、`codex` / `glm` などの単独プロファイルを指定します。`mixed` は指定できず、`cwd` は MCP 起動ディレクトリ配下の絶対パスの実ディレクトリに限られます。通常のツール権限制約を維持し、MCP 接続は1接続につき直列です。`session_id` の履歴再開は同じ MCP プロセス内に限られ、プロセスを越えて引き継がれません。プロンプトや対象ファイルが選択先 provider に送信されることを確認してください。

秘密値や実会話ログをスキル・エージェント定義に書かず、既存ファイルは確認と承認なしに上書きしないでください。実認証や実サービス接続はこのセットアップ手順に含みません。

## 混在 profile とデータ境界

`mixed` を利用するには、対象プロファイルに `allow_cross_provider = true` が必要です。選択の優先順は `--profile mixed`、`CCPORT_PROFILE=mixed`、`config.toml` の `default_profile` です。組み込みの既定は `codex` のままですが、`ccport profiles set-default mixed`（または `default_profile = 'mixed'`）で変更すると、`ccport`、`ccport -p '…'`、`ccport serve` で混在プロファイルを選べます。

既定や環境変数で選んだ場合も、混在での初回対話起動では、プロバイダー間でデータが送信されることへの確認が表示されます。非対話起動と `-p` では確認を表示しません。`ephemeral`、`--direct`、`ccport mcp` の委譲では混在プロファイルを利用できません。

混在ではプロンプト、会話履歴、許可されたツール結果などが選択先の事業者へ送信され得ます。異なる provider 間での reasoning 署名や不透明データの持ち越しは制限されますが、これは履歴をローカルに保つ保証ではありません。Claude passthrough は Claude のリクエストを proxy 経由で中継するため、ccport がデータ経路に入ります。proxy は loopback のみに bind し、インターネットや LAN に公開しないでください。

Claude Code の設定分離は OS sandbox ではありません。共有元から取り込んだ hooks、MCP、agents、skills 等は任意コード実行や外部送信を行う可能性があるため、信頼できるものだけを利用してください。

### モデルスロットの個別割り当て

`config.toml` では、`main`・`subagent`・`small` を維持したまま `fable`・`opus`・`sonnet`・`haiku` を個別に指定できます。次は `mixed` の例です。初期設定の `[profiles.mixed]` 内にある `slots = { ... }` 行を削除してから、下の表をファイル末尾に追加してください。

```toml
[profiles.mixed.slots]
main = '@codex/default'
subagent = 'inherit'
small = '@codex/fast'
fable = 'codex:gpt-6.2-astra'
opus = 'claude-opus-5-5'
sonnet = 'codex:gpt-6.2-sol'
haiku = 'glm:glm-5.4'
```

`CCPORT_DEFAULT_FABLE_MODEL`・`CCPORT_DEFAULT_OPUS_MODEL`・`CCPORT_DEFAULT_SONNET_MODEL`・`CCPORT_DEFAULT_HAIKU_MODEL` は対応する TOML 設定より優先します。どちらも指定しなければ、`fable` / `opus` は `main`、`sonnet` は `subagent`（`inherit` なら `main`）、`haiku` は `small` を使います。モデル ID は `ccport models --profile mixed` で確認できます。未知の ID や、そのプロファイルで許可していないプロバイダーは起動時にエラーになります。

### 委譲ポリシー（任意）

`[sharing]` の `agent_delegation_policy = true` で `PreToolUse` と `ConfigChange` のフックを登録します。起動時に `CCPORT_DELEGATION_AGENTS` をカンマ区切りで設定すると、列挙した agent への最上位からの委譲だけを許可します。一覧が空の場合は委譲を拒否し、ネスト深度を確認できない呼び出しやセッション中の設定変更も拒否します。Claude Code 自体の権限を付与する機能ではありません。

## 利用条件と未検証事項

- **Z.AI Coding Plan:** Coding Plan の利用条件は公式に対応するツール・用途に制限される場合があります。統合 proxy、GLM 直結、第三者ツールでの委譲が契約上許可されるとは ccport は表明しません。最新の[公式ツール対応情報](https://docs.z.ai/devpack/tool/others)と契約を確認してください。技術的互換性は利用許可を意味せず、`doctor` の注意表示も許可の証明ではありません。
- **Claude:** Claude サブスクリプション、Claude Code、passthrough、委譲の利用は適用される各社の規約に従ってください。ccport は認証を複製しませんが、passthrough 中の通信は proxy を通過します。
- **Codex:** Codex の認証情報を使用する前に、適用される OpenAI の利用条件、アカウント種別、連携方法を確認してください。
- **実上流未検証:** 自動テストはスタブやローカル fixture を使い、有料 API や実アカウントには接続しません。実サービスに対する全 provider・全モデルの動作、各サービスからの承認、契約適合性は未検証です。テスト通過を実上流の動作確認やサービス提供者による承認と読み替えないでください。

実機で確認する際は、許可されたアカウントと非機密データを使い、(1) 各単独プロファイルでのログイン・起動、(2) GLM 直結のモデル・effort・実効コンテキスト窓、(3) Claude 直結のまま行う MCP 委譲と再開、(4) 混在の `/model` を使った各方向の切替を個別に検証してください。動作した Claude Code のバージョンと契約プランも記録し、互換性を確認できた範囲を明示してください。

## Bash 版からの移行

`ccport profiles init --from-bash` は許可された `CCPORT_*` 環境変数を TOML の初期設定へ変換します。対象は `CCPORT_MODEL`、`CCPORT_SMALL_MODEL`、`CCPORT_SUBAGENT_MODEL`、`CCPORT_EFFORT`、`CCPORT_COMPACT_WINDOW`、`CCPORT_MAX_CONTEXT_TOKENS`、`CCPORT_CONFIG_DIR` などの明示 whitelist のみです。会話 JSONL、認証情報、settings、旧 proxy の状態を移行・変更しません。既存環境をバックアップし、移行内容を確認してから利用してください。同一の更新可能な credential を旧版と新版で同時利用しないでください。

## セキュリティと報告

- credential、セッション、会話履歴、設定を共有・公開しないでください。鍵を issue、ログ、コマンド履歴に含めないでください。
- `auth login` / `logout` は ccport 所有の資格情報だけを更新します。外部認証ファイルは明示選択時の読み取り専用です。プロキシの秘密は診断出力に含めませんが、ローカル設定や共有 hooks/MCP のリスクは残ります。
- 脆弱性の疑いがある場合は、再現に実 credential や実データを含めず、公開 issue に秘密を書かないでください。

## テスト

Rust とインストーラーの検証は次の通りです。

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
bash -n install.sh
bash tests/install_test.sh
```

テストはモック上流、一時ディレクトリ、スタブ CLI、明確なダミー資格情報を使い、実アカウントや有料 API を利用しません。秘密スキャンは Gitleaks で行います。

## ライセンスと帰属

ccport のライセンスは [MIT](LICENSE) です。取り込んだ upstream コードの由来、固定リビジョンと MIT 許諾文は [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) を参照してください。別途導入する Claude Code、各 provider の CLI・サービスおよび依存クレートにはそれぞれのライセンスと利用条件が適用されます。
