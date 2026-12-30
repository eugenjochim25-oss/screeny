# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API 钱包
perps-toolbar-add = 新建任务

# Summary chips
perps-chip-network = 网络
perps-network-mainnet = 主网
perps-network-testnet = 测试网
perps-chip-engine = 引擎
perps-engine-running = 运行中
perps-engine-stopped = 已停止
perps-chip-tasks = 任务
perps-chip-balance = 余额
perps-chip-free-margin = 可用保证金
perps-chip-account-mode = 账户模式
perps-account-mode-unified = 统一账户 / 组合保证金
perps-account-mode-standard = 标准
perps-chip-positions = 未平仓仓位
perps-chip-latency-p50 = 延迟 p50
perps-chip-latency-p95 = 延迟 p95

# Page notices
perps-load-failed = 无法加载永续合约数据
perps-notice-disabled-title = 永续合约跟单已关闭
perps-notice-disabled-message = 已存储的任务会列出，但不会跟单任何交易。请在配置中开启该模块以启动引擎。
perps-notice-stopped-title = 引擎未运行
perps-notice-stopped-message = 已存储的任务会列出，但引擎停止期间不会跟单任何交易。
perps-notice-guard-title = 市场数据流已中断
perps-notice-guard-message = 在数据流重新连接之前，不会跟单新的交易。
perps-notice-account-title = 尚未配置账户地址
perps-notice-account-message = 模拟任务无需账户即可运行。实盘交易需要在配置中填写账户地址。

# Sections
perps-tasks-title = 跟单任务
perps-positions-title = 未平仓仓位
perps-fills-title = 最近成交

# Copy task table
perps-tasks-empty = 暂无跟单任务
perps-col-name = 名称
perps-col-wallet = 钱包
perps-col-markets = 市场
perps-col-margin = 保证金
perps-col-leverage = 杠杆
perps-col-min-size = 最小规模
perps-col-slippage = 滑点
perps-col-mode = 模式
perps-col-status = 状态
perps-col-open = 持仓
perps-col-actions = 操作
perps-status-copying = 跟单中
perps-status-paused = 已暂停
perps-action-pause = 暂停
perps-action-resume = 恢复
perps-action-arm = 启用实盘
perps-action-disarm = 切回模拟

# Open position table
perps-positions-empty = 暂无未平仓仓位
perps-col-market = 市场
perps-col-side = 方向
perps-col-size = 规模
perps-col-entry = 入场价
perps-col-mark = 标记价
perps-col-notional = 名义价值
perps-col-pnl = 盈亏
perps-col-opened = 开仓时间
perps-side-long = 多头
perps-side-short = 空头
perps-action-close = 平仓

# Fill table
perps-fills-empty = 暂无成交记录
perps-col-time = 时间
perps-col-price = 价格
perps-col-fee = 费用
perps-col-realized = 已实现盈亏
perps-side-buy = 买入
perps-side-sell = 卖出

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = 新建跟单任务
perps-editor-title-edit = 编辑跟单任务
perps-editor-sub = 仅支持 BTC、ETH 和 SOL
perps-field-name = 名称
perps-field-address = 钱包地址
perps-field-address-hint = 要跟单的钱包的 0x 地址。
perps-field-coins = 市场
perps-field-coins-hint = 用逗号分隔，例如 BTC, ETH, SOL。
perps-field-margin = 每笔保证金
perps-field-leverage = 最大杠杆
perps-field-min-size = 来源最小规模
perps-field-min-size-hint = 被跟单的交易必须至少达到此规模。
perps-field-slippage = 入场滑点
perps-field-close-slippage = 出场滑点
perps-editor-error-invalid = 请填写所有字段。杠杆必须为整数。

# Trading mode dialog
perps-mode-title = 交易模式
perps-mode-arm-warning = 实盘任务会使用已存储的 API 钱包下达真实订单。没有止损，也没有每日限额；被跟单的钱包平仓时，仓位也会随之平仓。
perps-mode-phrase-label = 输入 { $phrase } 以确认
perps-mode-arm = 启用实盘
perps-mode-disarm = 切回模拟
perps-mode-disarm-text = 任务将切回模拟。实盘仓位会一直保留，直到被跟单的钱包将其平仓。
perps-mode-block-paused = 任务已暂停。请先恢复。
perps-mode-block-open-positions = 任务仍有未平仓仓位。请先平仓。
perps-mode-block-module-off = 永续合约模块已关闭。
perps-mode-block-account = 尚未配置账户地址。
perps-mode-block-wallet = 尚未存储 API 钱包。
perps-mode-block-status = 模块状态未知。请刷新页面后重试。

# API wallet dialog
perps-wallet-title = API 钱包
perps-wallet-sub = 代表您的账户进行交易
perps-wallet-stored = 已存储的钱包：{ $address }
perps-wallet-missing = 尚未存储 API 钱包。
perps-wallet-key-label = 私钥
perps-wallet-key-hint = 密钥只会发送一次，之后不再显示。它会在本机加密存储。
perps-wallet-key-missing = 请输入私钥。
perps-wallet-locked = 有实盘任务正在跟单。更改 API 钱包前请先将其暂停。
perps-wallet-remove = 移除钱包
perps-wallet-remove-title = 移除 API 钱包？
perps-wallet-remove-message = 在存储新的 API 钱包之前，实盘任务将无法再下单。

# Confirmations
perps-close-title = 平掉此仓位？
perps-close-message = 规模为 { $size } 的 { $side } { $coin } 仓位将按市价平仓。
perps-close-confirm = 平仓
perps-delete-title = 删除此任务？
perps-delete-message = “{ $name }”将连同其设置一起删除。
perps-pause-title = 暂停此任务？
perps-pause-message = “{ $name }”仍有未平仓仓位。这些仓位会一直保留，直到被跟单的钱包将其平仓。

# Toasts
perps-toast-task-created = 任务已创建
perps-toast-task-updated = 任务已更新
perps-toast-task-deleted = 任务已删除
perps-toast-task-paused = 任务已暂停
perps-toast-task-resumed = 任务已恢复
perps-toast-mode-live = 任务已启用实盘
perps-toast-mode-paper = 任务已切回模拟
perps-toast-position-closed = 已平仓
perps-toast-position-close-pending = 已请求平仓
perps-toast-wallet-stored = API 钱包已存储
perps-toast-wallet-removed = API 钱包已移除
perps-toast-failed = 请求失败
perps-warning-open-positions = 该任务仍有未平仓仓位。
perps-request-failed = 请求失败。

# Dialog close buttons
perps-dialog-close =
    .aria-label = 关闭
