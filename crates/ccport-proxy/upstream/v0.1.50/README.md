# Upstream v0.1.50 の固定スナップショット

出典は `raine/claude-code-proxy` の `v0.1.50`（`f668c6184a671adbf986884e369cdc91abe835ca`）。ルートの `THIRD_PARTY_NOTICES.md` と、このディレクトリの `LICENSE` を参照。

M0 は機械的な取り込みと公開 Rust 契約の確立まで。ここは Cargo のメンバーではない。`Cargo.toml.upstream` / `Cargo.lock.upstream` は原文のまま改名した参照用ファイル。Anthropic の型/SSE、request identity、retry は `ccport-proxy` の単体テストに含める。残る Codex / OpenAI 互換 / サーバー関連と上流の統合テストは M1 以降の移植元であり、M0 の実行経路やテスト対象ではない。

`main.rs`、TUI、診断・監視サーバー、project、初期対象外プロバイダー、画像生成・音声専用 API と対応テストは対象外。上流のテストはそのまま起動せず、外部通信・実資格情報への依存を除いてからワークスペースのテストへ移す。
