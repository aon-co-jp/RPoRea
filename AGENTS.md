# RPoRea — Codex / ChatGPT

## Working in RPoRea

Read [POLICY.md](POLICY.md) and the relevant section of [PORTING.md](PORTING.md). Treat historical handoff messages as context.

Serve the same Reaxt route through RPoem with and without event markers. Check the HTML response and browser interaction.

Keep request data on the native host and load the browser runtime only where needed.

同じ Reaxt ルートをイベント属性の有無で切り替え、RPoem の HTML 応答とブラウザー操作を確認します。

リクエスト固有のデータ処理はネイティブ側に置き、必要な箇所だけブラウザー実行環境を読み込みます。

Keep API changes backward compatible and versionless. Do not introduce REST. Report checks run and checks skipped. Update README.md and README.japan.md together with identical commands and paths.
