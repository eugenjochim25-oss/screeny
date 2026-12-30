# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API wallet
perps-toolbar-add = New task

# Summary chips
perps-chip-network = Network
perps-network-mainnet = Mainnet
perps-network-testnet = Testnet
perps-chip-engine = Engine
perps-engine-running = Running
perps-engine-stopped = Stopped
perps-chip-tasks = Tasks
perps-chip-balance = Balance
perps-chip-free-margin = Free margin
perps-chip-account-mode = Account mode
perps-account-mode-unified = Unified / Portfolio
perps-account-mode-standard = Standard
perps-chip-positions = Open positions
perps-chip-latency-p50 = Latency p50
perps-chip-latency-p95 = Latency p95

# Page notices
perps-load-failed = Perps data could not be loaded
perps-notice-disabled-title = Perps copy trading is switched off
perps-notice-disabled-message = Stored tasks are listed, but nothing is copied. Switch the module on in the configuration to start the engine.
perps-notice-stopped-title = The engine is not running
perps-notice-stopped-message = Stored tasks are listed, but nothing is copied while the engine is stopped.
perps-notice-guard-title = The market stream is interrupted
perps-notice-guard-message = New trades are not copied until the stream is connected again.
perps-notice-account-title = No account address is configured
perps-notice-account-message = Paper tasks run without an account. Live trading needs the account address in the configuration.

# Sections
perps-tasks-title = Copy tasks
perps-positions-title = Open positions
perps-fills-title = Recent fills

# Copy task table
perps-tasks-empty = No copy tasks yet
perps-col-name = Name
perps-col-wallet = Wallet
perps-col-markets = Markets
perps-col-margin = Margin
perps-col-leverage = Leverage
perps-col-min-size = Min size
perps-col-slippage = Slippage
perps-col-mode = Mode
perps-col-status = Status
perps-col-open = Open
perps-col-actions = Actions
perps-status-copying = Copying
perps-status-paused = Paused
perps-action-pause = Pause
perps-action-resume = Resume
perps-action-arm = Arm live
perps-action-disarm = Back to paper

# Open position table
perps-positions-empty = No open positions
perps-col-market = Market
perps-col-side = Side
perps-col-size = Size
perps-col-entry = Entry
perps-col-mark = Mark
perps-col-notional = Notional
perps-col-pnl = PnL
perps-col-opened = Opened
perps-side-long = Long
perps-side-short = Short
perps-action-close = Close

# Fill table
perps-fills-empty = No fills yet
perps-col-time = Time
perps-col-price = Price
perps-col-fee = Fee
perps-col-realized = Realized PnL
perps-side-buy = Buy
perps-side-sell = Sell

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = New copy task
perps-editor-title-edit = Edit copy task
perps-editor-sub = BTC, ETH and SOL only
perps-field-name = Name
perps-field-address = Wallet address
perps-field-address-hint = The 0x address of the wallet to copy.
perps-field-coins = Markets
perps-field-coins-hint = Comma separated, for example BTC, ETH, SOL.
perps-field-margin = Margin per trade
perps-field-leverage = Max leverage
perps-field-min-size = Min source size
perps-field-min-size-hint = The copied trade must be at least this large.
perps-field-slippage = Entry slippage
perps-field-close-slippage = Exit slippage
perps-editor-error-invalid = Fill in every field. Leverage must be a whole number.

# Trading mode dialog
perps-mode-title = Trading mode
perps-mode-arm-warning = Live tasks place real orders with the stored API wallet. There is no stop-loss and no daily limit; a position is closed when the copied wallet closes it.
perps-mode-phrase-label = Type { $phrase } to confirm
perps-mode-arm = Arm live
perps-mode-disarm = Back to paper
perps-mode-disarm-text = The task goes back to paper. Live positions stay open until the copied wallet closes them.
perps-mode-block-paused = The task is paused. Resume it first.
perps-mode-block-open-positions = The task has open positions. They must be closed first.
perps-mode-block-module-off = The perps module is switched off.
perps-mode-block-account = No account address is configured.
perps-mode-block-wallet = No API wallet is stored.
perps-mode-block-status = The module status is unknown. Reload the page and try again.

# API wallet dialog
perps-wallet-title = API wallet
perps-wallet-sub = Trades on behalf of your account
perps-wallet-stored = Stored wallet: { $address }
perps-wallet-missing = No API wallet is stored.
perps-wallet-key-label = Private key
perps-wallet-key-hint = The key is sent once and never shown again. It is stored encrypted on this machine.
perps-wallet-key-missing = Enter the private key.
perps-wallet-locked = A live task is copying. Pause it before changing the API wallet.
perps-wallet-remove = Remove wallet
perps-wallet-remove-title = Remove the API wallet?
perps-wallet-remove-message = Live tasks can no longer place orders until a new API wallet is stored.

# Confirmations
perps-close-title = Close this position?
perps-close-message = The { $side } { $coin } position of { $size } is closed at market.
perps-close-confirm = Close position
perps-delete-title = Delete this task?
perps-delete-message = { $name } is deleted with its settings.
perps-pause-title = Pause this task?
perps-pause-message = { $name } still has open positions. They stay open until the copied wallet closes them.

# Toasts
perps-toast-task-created = Task created
perps-toast-task-updated = Task updated
perps-toast-task-deleted = Task deleted
perps-toast-task-paused = Task paused
perps-toast-task-resumed = Task resumed
perps-toast-mode-live = Task armed for live trading
perps-toast-mode-paper = Task back to paper
perps-toast-position-closed = Position closed
perps-toast-position-close-pending = Close requested
perps-toast-wallet-stored = API wallet stored
perps-toast-wallet-removed = API wallet removed
perps-toast-failed = Request failed
perps-warning-open-positions = The task still has open positions.
perps-request-failed = The request failed.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Close
