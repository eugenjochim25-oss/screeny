# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = Dompet API
perps-toolbar-add = Tugas baru

# Summary chips
perps-chip-network = Jaringan
perps-network-mainnet = Mainnet
perps-network-testnet = Testnet
perps-chip-engine = Mesin
perps-engine-running = Berjalan
perps-engine-stopped = Berhenti
perps-chip-tasks = Tugas
perps-chip-balance = Saldo
perps-chip-free-margin = Margin bebas
perps-chip-account-mode = Mode akun
perps-account-mode-unified = Terpadu / Portofolio
perps-account-mode-standard = Standar
perps-chip-positions = Posisi terbuka
perps-chip-latency-p50 = Latensi p50
perps-chip-latency-p95 = Latensi p95

# Page notices
perps-load-failed = Data perps tidak dapat dimuat
perps-notice-disabled-title = Copy trading perps dinonaktifkan
perps-notice-disabled-message = Tugas tersimpan tetap ditampilkan, tetapi tidak ada yang disalin. Aktifkan modul di konfigurasi untuk menjalankan mesin.
perps-notice-stopped-title = Mesin tidak berjalan
perps-notice-stopped-message = Tugas tersimpan tetap ditampilkan, tetapi tidak ada yang disalin selama mesin berhenti.
perps-notice-guard-title = Stream pasar terputus
perps-notice-guard-message = Trade baru tidak disalin sampai stream terhubung kembali.
perps-notice-account-title = Alamat akun belum dikonfigurasi
perps-notice-account-message = Tugas paper berjalan tanpa akun. Trading live memerlukan alamat akun di konfigurasi.

# Sections
perps-tasks-title = Tugas salin
perps-positions-title = Posisi terbuka
perps-fills-title = Fill terbaru

# Copy task table
perps-tasks-empty = Belum ada tugas salin
perps-col-name = Nama
perps-col-wallet = Dompet
perps-col-markets = Pasar
perps-col-margin = Margin
perps-col-leverage = Leverage
perps-col-min-size = Ukuran min
perps-col-slippage = Slippage
perps-col-mode = Mode
perps-col-status = Status
perps-col-open = Terbuka
perps-col-actions = Aksi
perps-status-copying = Menyalin
perps-status-paused = Dijeda
perps-action-pause = Jeda
perps-action-resume = Lanjutkan
perps-action-arm = Aktifkan live
perps-action-disarm = Kembali ke Paper

# Open position table
perps-positions-empty = Tidak ada posisi terbuka
perps-col-market = Pasar
perps-col-side = Sisi
perps-col-size = Ukuran
perps-col-entry = Entry
perps-col-mark = Mark
perps-col-notional = Notional
perps-col-pnl = P&L
perps-col-opened = Dibuka
perps-side-long = Long
perps-side-short = Short
perps-action-close = Tutup

# Fill table
perps-fills-empty = Belum ada fill
perps-col-time = Waktu
perps-col-price = Harga
perps-col-fee = Biaya
perps-col-realized = P&L Terealisasi
perps-side-buy = Beli
perps-side-sell = Jual

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Tugas salin baru
perps-editor-title-edit = Ubah tugas salin
perps-editor-sub = Hanya BTC, ETH dan SOL
perps-field-name = Nama
perps-field-address = Alamat dompet
perps-field-address-hint = Alamat 0x dompet yang akan disalin.
perps-field-coins = Pasar
perps-field-coins-hint = Dipisahkan koma, misalnya BTC, ETH, SOL.
perps-field-margin = Margin per trade
perps-field-leverage = Leverage maksimum
perps-field-min-size = Min ukuran sumber
perps-field-min-size-hint = Trade yang disalin harus setidaknya sebesar ini.
perps-field-slippage = Slippage entry
perps-field-close-slippage = Slippage exit
perps-editor-error-invalid = Isi semua kolom. Leverage harus berupa bilangan bulat.

# Trading mode dialog
perps-mode-title = Mode trading
perps-mode-arm-warning = Tugas live menempatkan order sungguhan dengan dompet API yang tersimpan. Tidak ada stop loss dan tidak ada batas harian; posisi ditutup saat dompet yang disalin menutupnya.
perps-mode-phrase-label = Ketik { $phrase } untuk mengonfirmasi
perps-mode-arm = Aktifkan live
perps-mode-disarm = Kembali ke Paper
perps-mode-disarm-text = Tugas kembali ke Paper. Posisi live tetap terbuka sampai dompet yang disalin menutupnya.
perps-mode-block-paused = Tugas dijeda. Lanjutkan terlebih dahulu.
perps-mode-block-open-positions = Tugas memiliki posisi terbuka. Posisi tersebut harus ditutup terlebih dahulu.
perps-mode-block-module-off = Modul perps dinonaktifkan.
perps-mode-block-account = Alamat akun belum dikonfigurasi.
perps-mode-block-wallet = Tidak ada dompet API yang tersimpan.
perps-mode-block-status = Status modul tidak diketahui. Muat ulang halaman dan coba lagi.

# API wallet dialog
perps-wallet-title = Dompet API
perps-wallet-sub = Trading atas nama akun Anda
perps-wallet-stored = Dompet tersimpan: { $address }
perps-wallet-missing = Tidak ada dompet API yang tersimpan.
perps-wallet-key-label = Private key
perps-wallet-key-hint = Kunci dikirim sekali dan tidak pernah ditampilkan lagi. Kunci disimpan dalam bentuk terenkripsi di perangkat ini.
perps-wallet-key-missing = Masukkan private key.
perps-wallet-locked = Tugas live sedang menyalin. Jeda tugas tersebut sebelum mengubah dompet API.
perps-wallet-remove = Hapus dompet
perps-wallet-remove-title = Hapus dompet API?
perps-wallet-remove-message = Tugas live tidak dapat lagi menempatkan order sampai dompet API baru disimpan.

# Confirmations
perps-close-title = Tutup posisi ini?
perps-close-message = Posisi { $side } { $coin } sebesar { $size } ditutup pada harga pasar.
perps-close-confirm = Tutup posisi
perps-delete-title = Hapus tugas ini?
perps-delete-message = { $name } dihapus beserta pengaturannya.
perps-pause-title = Jeda tugas ini?
perps-pause-message = { $name } masih memiliki posisi terbuka. Posisi tersebut tetap terbuka sampai dompet yang disalin menutupnya.

# Toasts
perps-toast-task-created = Tugas dibuat
perps-toast-task-updated = Tugas diperbarui
perps-toast-task-deleted = Tugas dihapus
perps-toast-task-paused = Tugas dijeda
perps-toast-task-resumed = Tugas dilanjutkan
perps-toast-mode-live = Tugas diaktifkan untuk trading live
perps-toast-mode-paper = Tugas kembali ke Paper
perps-toast-position-closed = Posisi ditutup
perps-toast-position-close-pending = Penutupan diminta
perps-toast-wallet-stored = Dompet API disimpan
perps-toast-wallet-removed = Dompet API dihapus
perps-toast-failed = Permintaan gagal
perps-warning-open-positions = Tugas masih memiliki posisi terbuka.
perps-request-failed = Permintaan gagal.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Tutup
