# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = Ví API
perps-toolbar-add = Tác vụ mới

# Summary chips
perps-chip-network = Mạng
perps-network-mainnet = Mainnet
perps-network-testnet = Testnet
perps-chip-engine = Công cụ
perps-engine-running = Đang chạy
perps-engine-stopped = Đã dừng
perps-chip-tasks = Tác vụ
perps-chip-balance = Số dư
perps-chip-free-margin = Ký quỹ khả dụng
perps-chip-account-mode = Chế độ tài khoản
perps-account-mode-unified = Hợp nhất / Danh mục
perps-account-mode-standard = Tiêu chuẩn
perps-chip-positions = Vị thế đang mở
perps-chip-latency-p50 = Độ trễ p50
perps-chip-latency-p95 = Độ trễ p95

# Page notices
perps-load-failed = Không tải được dữ liệu perps
perps-notice-disabled-title = Copy trading perps đang tắt
perps-notice-disabled-message = Các tác vụ đã lưu vẫn được liệt kê, nhưng không có gì được copy. Hãy bật mô-đun trong cấu hình để khởi động công cụ.
perps-notice-stopped-title = Công cụ không chạy
perps-notice-stopped-message = Các tác vụ đã lưu vẫn được liệt kê, nhưng không có gì được copy khi công cụ đang dừng.
perps-notice-guard-title = Luồng thị trường bị gián đoạn
perps-notice-guard-message = Các giao dịch mới không được copy cho đến khi luồng được kết nối lại.
perps-notice-account-title = Chưa cấu hình địa chỉ tài khoản
perps-notice-account-message = Các tác vụ thử nghiệm chạy mà không cần tài khoản. Giao dịch live cần địa chỉ tài khoản trong cấu hình.

# Sections
perps-tasks-title = Tác vụ copy
perps-positions-title = Vị thế đang mở
perps-fills-title = Lệnh khớp gần đây

# Copy task table
perps-tasks-empty = Chưa có tác vụ copy nào
perps-col-name = Tên
perps-col-wallet = Ví
perps-col-markets = Thị trường
perps-col-margin = Ký quỹ
perps-col-leverage = Đòn bẩy
perps-col-min-size = Quy mô tối thiểu
perps-col-slippage = Trượt giá
perps-col-mode = Chế độ
perps-col-status = Trạng thái
perps-col-open = Đang mở
perps-col-actions = Thao tác
perps-status-copying = Đang copy
perps-status-paused = Đã tạm dừng
perps-action-pause = Tạm dừng
perps-action-resume = Tiếp tục
perps-action-arm = Kích hoạt chạy thật
perps-action-disarm = Quay lại thử nghiệm

# Open position table
perps-positions-empty = Không có vị thế nào đang mở
perps-col-market = Thị trường
perps-col-side = Phía
perps-col-size = Quy mô
perps-col-entry = Giá vào
perps-col-mark = Giá định giá
perps-col-notional = Danh nghĩa
perps-col-pnl = P&L
perps-col-opened = Đã mở
perps-side-long = Long
perps-side-short = Short
perps-action-close = Đóng

# Fill table
perps-fills-empty = Chưa có lệnh khớp nào
perps-col-time = Thời gian
perps-col-price = Giá
perps-col-fee = Phí
perps-col-realized = P&L đã chốt
perps-side-buy = Mua
perps-side-sell = Bán

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Tác vụ copy mới
perps-editor-title-edit = Sửa tác vụ copy
perps-editor-sub = Chỉ BTC, ETH và SOL
perps-field-name = Tên
perps-field-address = Địa chỉ ví
perps-field-address-hint = Địa chỉ 0x của ví cần copy.
perps-field-coins = Thị trường
perps-field-coins-hint = Cách nhau bằng dấu phẩy, ví dụ BTC, ETH, SOL.
perps-field-margin = Ký quỹ mỗi lệnh
perps-field-leverage = Đòn bẩy tối đa
perps-field-min-size = Quy mô nguồn tối thiểu
perps-field-min-size-hint = Giao dịch được copy phải đạt ít nhất mức này.
perps-field-slippage = Trượt giá khi vào lệnh
perps-field-close-slippage = Trượt giá khi thoát lệnh
perps-editor-error-invalid = Hãy điền mọi trường. Đòn bẩy phải là số nguyên.

# Trading mode dialog
perps-mode-title = Chế độ giao dịch
perps-mode-arm-warning = Các tác vụ live đặt lệnh thật bằng ví API đã lưu. Không có stop loss và không có giới hạn mỗi ngày; vị thế được đóng khi ví được copy đóng nó.
perps-mode-phrase-label = Nhập { $phrase } để xác nhận
perps-mode-arm = Kích hoạt chạy thật
perps-mode-disarm = Quay lại thử nghiệm
perps-mode-disarm-text = Tác vụ quay lại chế độ thử nghiệm. Các vị thế live vẫn mở cho đến khi ví được copy đóng chúng.
perps-mode-block-paused = Tác vụ đang tạm dừng. Hãy tiếp tục nó trước.
perps-mode-block-open-positions = Tác vụ có vị thế đang mở. Cần đóng chúng trước.
perps-mode-block-module-off = Mô-đun perps đang tắt.
perps-mode-block-account = Chưa cấu hình địa chỉ tài khoản.
perps-mode-block-wallet = Chưa lưu ví API nào.
perps-mode-block-status = Không rõ trạng thái của mô-đun. Hãy tải lại trang và thử lại.

# API wallet dialog
perps-wallet-title = Ví API
perps-wallet-sub = Giao dịch thay mặt tài khoản của bạn
perps-wallet-stored = Ví đã lưu: { $address }
perps-wallet-missing = Chưa lưu ví API nào.
perps-wallet-key-label = Khóa riêng tư
perps-wallet-key-hint = Khóa chỉ được gửi một lần và không bao giờ hiện lại. Khóa được lưu dưới dạng mã hóa trên máy này.
perps-wallet-key-missing = Hãy nhập khóa riêng tư.
perps-wallet-locked = Một tác vụ live đang copy. Hãy tạm dừng nó trước khi thay đổi ví API.
perps-wallet-remove = Gỡ ví
perps-wallet-remove-title = Gỡ ví API?
perps-wallet-remove-message = Các tác vụ live sẽ không thể đặt lệnh cho đến khi lưu một ví API mới.

# Confirmations
perps-close-title = Đóng vị thế này?
perps-close-message = Vị thế { $side } { $coin } quy mô { $size } sẽ được đóng theo giá thị trường.
perps-close-confirm = Đóng vị thế
perps-delete-title = Xóa tác vụ này?
perps-delete-message = “{ $name }” sẽ bị xóa cùng các cài đặt của nó.
perps-pause-title = Tạm dừng tác vụ này?
perps-pause-message = “{ $name }” vẫn còn vị thế đang mở. Chúng vẫn mở cho đến khi ví được copy đóng chúng.

# Toasts
perps-toast-task-created = Đã tạo tác vụ
perps-toast-task-updated = Đã cập nhật tác vụ
perps-toast-task-deleted = Đã xóa tác vụ
perps-toast-task-paused = Đã tạm dừng tác vụ
perps-toast-task-resumed = Đã tiếp tục tác vụ
perps-toast-mode-live = Đã kích hoạt chạy thật cho tác vụ
perps-toast-mode-paper = Tác vụ đã quay lại thử nghiệm
perps-toast-position-closed = Đã đóng vị thế
perps-toast-position-close-pending = Đã yêu cầu đóng
perps-toast-wallet-stored = Đã lưu ví API
perps-toast-wallet-removed = Đã gỡ ví API
perps-toast-failed = Yêu cầu thất bại
perps-warning-open-positions = Tác vụ vẫn còn vị thế đang mở.
perps-request-failed = Yêu cầu thất bại.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Đóng
