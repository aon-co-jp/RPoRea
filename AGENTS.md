# RPoRea — Codex / ChatGPT

## Working in RPoRea

Read [POLICY.md](POLICY.md) and the relevant section of [PORTING.md](PORTING.md). Treat historical handoff messages as context.

Serve the same Reaxt route through RPoem with and without event markers. Check the HTML response and browser interaction.

Keep request data on the native host and load the browser runtime only where needed.

同じ Reaxt ルートをイベント属性の有無で切り替え、RPoem の HTML 応答とブラウザー操作を確認します。

リクエスト固有のデータ処理はネイティブ側に置き、必要な箇所だけブラウザー実行環境を読み込みます。

Keep API changes backward compatible and versionless. Do not introduce REST. Report checks run and checks skipped. Update README.md and README.japan.md together with identical commands and paths.

## RPoRea — proposal review / 設計案の確認

Test two simultaneous sessions for isolation and check callback lifetime through shutdown.

同時に2セッションを用意して状態の分離を調べ、終了時までコールバックの寿命を確認します。

Check [PORTING.md](PORTING.md) and [POLICY.md](POLICY.md). Keep proposals separate from measured results. / 設計案と実測結果を区別します。 Maintain existing README translations together. / 既存の各言語版 README を同期します。

[Reaxt](https://github.com/aon-co-jp/Reaxt/blob/main/HYBRID.md) · [Rnpm](https://github.com/aon-co-jp/Rnpm) · [RStd](https://github.com/aon-co-jp/RStd/blob/main/MEMORY.md)
