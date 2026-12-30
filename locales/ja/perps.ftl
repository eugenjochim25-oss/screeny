# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API ウォレット
perps-toolbar-add = 新しいタスク

# Summary chips
perps-chip-network = ネットワーク
perps-network-mainnet = メインネット
perps-network-testnet = テストネット
perps-chip-engine = エンジン
perps-engine-running = 実行中
perps-engine-stopped = 停止中
perps-chip-tasks = タスク
perps-chip-balance = 残高
perps-chip-free-margin = 余剰証拠金
perps-chip-account-mode = 口座モード
perps-account-mode-unified = ユニファイド / ポートフォリオ
perps-account-mode-standard = スタンダード
perps-chip-positions = オープンポジション
perps-chip-latency-p50 = レイテンシ p50
perps-chip-latency-p95 = レイテンシ p95

# Page notices
perps-load-failed = Perps データを読み込めませんでした
perps-notice-disabled-title = Perps コピートレードはオフです
perps-notice-disabled-message = 保存済みのタスクは一覧に表示されますが、何もコピーされません。エンジンを起動するには、設定でモジュールをオンにしてください。
perps-notice-stopped-title = エンジンが実行されていません
perps-notice-stopped-message = 保存済みのタスクは一覧に表示されますが、エンジンが停止している間は何もコピーされません。
perps-notice-guard-title = マーケットストリームが中断しています
perps-notice-guard-message = ストリームが再接続するまで、新しい取引はコピーされません。
perps-notice-account-title = アカウントアドレスが設定されていません
perps-notice-account-message = ペーパータスクはアカウントなしで実行されます。ライブ取引には、設定にアカウントアドレスが必要です。

# Sections
perps-tasks-title = コピータスク
perps-positions-title = オープンポジション
perps-fills-title = 最近の約定

# Copy task table
perps-tasks-empty = コピータスクはまだありません
perps-col-name = 名前
perps-col-wallet = ウォレット
perps-col-markets = マーケット
perps-col-margin = 証拠金
perps-col-leverage = レバレッジ
perps-col-min-size = 最小サイズ
perps-col-slippage = スリッページ
perps-col-mode = モード
perps-col-status = 状態
perps-col-open = オープン数
perps-col-actions = 操作
perps-status-copying = コピー中
perps-status-paused = 一時停止中
perps-action-pause = 一時停止
perps-action-resume = 再開
perps-action-arm = ライブを有効化
perps-action-disarm = ペーパーに戻す

# Open position table
perps-positions-empty = オープンポジションはありません
perps-col-market = マーケット
perps-col-side = 方向
perps-col-size = サイズ
perps-col-entry = エントリー
perps-col-mark = マーク価格
perps-col-notional = 想定元本
perps-col-pnl = 損益
perps-col-opened = オープン時刻
perps-side-long = ロング
perps-side-short = ショート
perps-action-close = クローズ

# Fill table
perps-fills-empty = 約定はまだありません
perps-col-time = 時刻
perps-col-price = 価格
perps-col-fee = 手数料
perps-col-realized = 確定損益
perps-side-buy = 購入
perps-side-sell = 売却

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = 新しいコピータスク
perps-editor-title-edit = コピータスクを編集
perps-editor-sub = BTC、ETH、SOL のみ
perps-field-name = 名前
perps-field-address = ウォレットアドレス
perps-field-address-hint = コピーするウォレットの 0x アドレスです。
perps-field-coins = マーケット
perps-field-coins-hint = カンマ区切りで入力します。例: BTC, ETH, SOL。
perps-field-margin = 1 取引あたりの証拠金
perps-field-leverage = 最大レバレッジ
perps-field-min-size = コピー元の最小サイズ
perps-field-min-size-hint = コピーする取引は、少なくともこの大きさである必要があります。
perps-field-slippage = エントリーのスリッページ
perps-field-close-slippage = エグジットのスリッページ
perps-editor-error-invalid = すべての項目を入力してください。レバレッジは整数にしてください。

# Trading mode dialog
perps-mode-title = 取引モード
perps-mode-arm-warning = ライブのタスクは、保存済みの API ウォレットで実際の注文を出します。損切りも 1 日の上限もありません。ポジションは、コピー元のウォレットがクローズするとクローズされます。
perps-mode-phrase-label = 確認のため { $phrase } と入力してください
perps-mode-arm = ライブを有効化
perps-mode-disarm = ペーパーに戻す
perps-mode-disarm-text = タスクはペーパーに戻ります。ライブのポジションは、コピー元のウォレットがクローズするまで開いたままです。
perps-mode-block-paused = タスクは一時停止中です。先に再開してください。
perps-mode-block-open-positions = タスクにオープンポジションがあります。先にクローズしてください。
perps-mode-block-module-off = Perps モジュールはオフです。
perps-mode-block-account = アカウントアドレスが設定されていません。
perps-mode-block-wallet = API ウォレットが保存されていません。
perps-mode-block-status = モジュールの状態が不明です。ページを再読み込みしてから、もう一度お試しください。

# API wallet dialog
perps-wallet-title = API ウォレット
perps-wallet-sub = アカウントに代わって取引します
perps-wallet-stored = 保存済みのウォレット: { $address }
perps-wallet-missing = API ウォレットが保存されていません。
perps-wallet-key-label = 秘密鍵
perps-wallet-key-hint = 鍵は 1 回だけ送信され、その後は表示されません。このマシン上で暗号化して保存されます。
perps-wallet-key-missing = 秘密鍵を入力してください。
perps-wallet-locked = ライブのタスクがコピー中です。API ウォレットを変更する前に、そのタスクを一時停止してください。
perps-wallet-remove = ウォレットを削除
perps-wallet-remove-title = API ウォレットを削除しますか？
perps-wallet-remove-message = 新しい API ウォレットを保存するまで、ライブのタスクは注文を出せません。

# Confirmations
perps-close-title = このポジションをクローズしますか？
perps-close-message = { $size } の { $coin } { $side } ポジションを成行でクローズします。
perps-close-confirm = ポジションをクローズ
perps-delete-title = このタスクを削除しますか？
perps-delete-message = 「{ $name }」は設定とともに削除されます。
perps-pause-title = このタスクを一時停止しますか？
perps-pause-message = 「{ $name }」にはまだオープンポジションがあります。コピー元のウォレットがクローズするまで開いたままです。

# Toasts
perps-toast-task-created = タスクを作成しました
perps-toast-task-updated = タスクを更新しました
perps-toast-task-deleted = タスクを削除しました
perps-toast-task-paused = タスクを一時停止しました
perps-toast-task-resumed = タスクを再開しました
perps-toast-mode-live = タスクのライブ取引を有効化しました
perps-toast-mode-paper = タスクをペーパーに戻しました
perps-toast-position-closed = ポジションをクローズしました
perps-toast-position-close-pending = クローズをリクエストしました
perps-toast-wallet-stored = API ウォレットを保存しました
perps-toast-wallet-removed = API ウォレットを削除しました
perps-toast-failed = リクエストに失敗しました
perps-warning-open-positions = タスクにはまだオープンポジションがあります。
perps-request-failed = リクエストに失敗しました。

# Dialog close buttons
perps-dialog-close =
    .aria-label = 閉じる
