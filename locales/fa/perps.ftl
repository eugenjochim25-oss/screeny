# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = کیف پول API
perps-toolbar-add = وظیفه جدید

# Summary chips
perps-chip-network = شبکه
perps-network-mainnet = شبکه اصلی
perps-network-testnet = شبکه آزمایشی
perps-chip-engine = موتور
perps-engine-running = در حال اجرا
perps-engine-stopped = متوقف
perps-chip-tasks = وظایف
perps-chip-balance = موجودی
perps-chip-free-margin = مارجین آزاد
perps-chip-account-mode = حالت حساب
perps-account-mode-unified = یکپارچه / پورتفولیو
perps-account-mode-standard = استاندارد
perps-chip-positions = پوزیشن‌های باز
perps-chip-latency-p50 = تأخیر p50
perps-chip-latency-p95 = تأخیر p95

# Page notices
perps-load-failed = بارگذاری داده‌های پرپس ممکن نشد
perps-notice-disabled-title = کپی‌تریدینگ پرپس خاموش است
perps-notice-disabled-message = وظایف ذخیره‌شده فهرست می‌شوند، اما چیزی کپی نمی‌شود. برای شروع موتور، ماژول را در پیکربندی روشن کنید.
perps-notice-stopped-title = موتور در حال اجرا نیست
perps-notice-stopped-message = وظایف ذخیره‌شده فهرست می‌شوند، اما تا وقتی موتور متوقف است چیزی کپی نمی‌شود.
perps-notice-guard-title = جریان بازار قطع شده است
perps-notice-guard-message = تا اتصال دوباره جریان، معاملات جدید کپی نمی‌شوند.
perps-notice-account-title = آدرس حساب پیکربندی نشده است
perps-notice-account-message = وظایف آزمایشی بدون حساب اجرا می‌شوند. معامله زنده به آدرس حساب در پیکربندی نیاز دارد.

# Sections
perps-tasks-title = وظایف کپی
perps-positions-title = پوزیشن‌های باز
perps-fills-title = اجراهای اخیر

# Copy task table
perps-tasks-empty = هنوز وظیفه کپی‌ای وجود ندارد
perps-col-name = نام
perps-col-wallet = کیف پول
perps-col-markets = بازارها
perps-col-margin = مارجین
perps-col-leverage = اهرم
perps-col-min-size = حداقل حجم
perps-col-slippage = اسلیپیج
perps-col-mode = حالت
perps-col-status = وضعیت
perps-col-open = باز
perps-col-actions = اقدامات
perps-status-copying = در حال کپی
perps-status-paused = متوقف
perps-action-pause = توقف
perps-action-resume = ازسرگیری
perps-action-arm = فعال‌سازی زنده
perps-action-disarm = بازگشت به آزمایشی

# Open position table
perps-positions-empty = هیچ پوزیشن بازی وجود ندارد
perps-col-market = بازار
perps-col-side = جهت
perps-col-size = حجم
perps-col-entry = ورود
perps-col-mark = قیمت فعلی
perps-col-notional = ارزش اسمی
perps-col-pnl = سود و زیان
perps-col-opened = باز شده
perps-side-long = لانگ
perps-side-short = شورت
perps-action-close = بستن

# Fill table
perps-fills-empty = هنوز اجرایی وجود ندارد
perps-col-time = زمان
perps-col-price = قیمت
perps-col-fee = کارمزد
perps-col-realized = سود و زیان تحقق‌یافته
perps-side-buy = خرید
perps-side-sell = فروش

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = وظیفه کپی جدید
perps-editor-title-edit = ویرایش وظیفه کپی
perps-editor-sub = فقط BTC، ETH و SOL
perps-field-name = نام
perps-field-address = آدرس کیف پول
perps-field-address-hint = آدرس 0x کیف پولی که باید کپی شود.
perps-field-coins = بازارها
perps-field-coins-hint = جداشده با کاما، مثلاً BTC، ETH، SOL.
perps-field-margin = مارجین هر معامله
perps-field-leverage = حداکثر اهرم
perps-field-min-size = حداقل حجم منبع
perps-field-min-size-hint = معامله کپی‌شده باید دست‌کم به این اندازه باشد.
perps-field-slippage = اسلیپیج ورود
perps-field-close-slippage = اسلیپیج خروج
perps-editor-error-invalid = همه فیلدها را پر کنید. اهرم باید عدد صحیح باشد.

# Trading mode dialog
perps-mode-title = حالت معامله
perps-mode-arm-warning = وظایف زنده با کیف پول API ذخیره‌شده سفارش واقعی ثبت می‌کنند. حد ضرر و محدودیت روزانه‌ای وجود ندارد؛ پوزیشن وقتی بسته می‌شود که کیف پول کپی‌شده آن را ببندد.
perps-mode-phrase-label = برای تأیید، { $phrase } را وارد کنید
perps-mode-arm = فعال‌سازی زنده
perps-mode-disarm = بازگشت به آزمایشی
perps-mode-disarm-text = وظیفه به حالت آزمایشی بازمی‌گردد. پوزیشن‌های زنده تا زمانی که کیف پول کپی‌شده آن‌ها را ببندد باز می‌مانند.
perps-mode-block-paused = وظیفه متوقف است. ابتدا آن را ازسر بگیرید.
perps-mode-block-open-positions = وظیفه پوزیشن باز دارد. ابتدا باید بسته شوند.
perps-mode-block-module-off = ماژول پرپس خاموش است.
perps-mode-block-account = آدرس حساب پیکربندی نشده است.
perps-mode-block-wallet = هیچ کیف پول API ذخیره نشده است.
perps-mode-block-status = وضعیت ماژول نامشخص است. صفحه را تازه‌سازی کنید و دوباره تلاش کنید.

# API wallet dialog
perps-wallet-title = کیف پول API
perps-wallet-sub = از طرف حساب شما معامله می‌کند
perps-wallet-stored = کیف پول ذخیره‌شده: { $address }
perps-wallet-missing = هیچ کیف پول API ذخیره نشده است.
perps-wallet-key-label = کلید خصوصی
perps-wallet-key-hint = کلید یک بار ارسال می‌شود و دیگر هرگز نمایش داده نمی‌شود. روی این دستگاه رمزگذاری و ذخیره می‌شود.
perps-wallet-key-missing = کلید خصوصی را وارد کنید.
perps-wallet-locked = یک وظیفه زنده در حال کپی است. پیش از تغییر کیف پول API آن را متوقف کنید.
perps-wallet-remove = حذف کیف پول
perps-wallet-remove-title = کیف پول API حذف شود؟
perps-wallet-remove-message = تا زمانی که کیف پول API جدیدی ذخیره نشود، وظایف زنده دیگر نمی‌توانند سفارش ثبت کنند.

# Confirmations
perps-close-title = این پوزیشن بسته شود؟
perps-close-message = پوزیشن { $side } { $coin } به حجم { $size } به قیمت بازار بسته می‌شود.
perps-close-confirm = بستن پوزیشن
perps-delete-title = این وظیفه حذف شود؟
perps-delete-message = «{ $name }» با تنظیماتش حذف می‌شود.
perps-pause-title = این وظیفه متوقف شود؟
perps-pause-message = «{ $name }» هنوز پوزیشن باز دارد. این پوزیشن‌ها تا زمانی که کیف پول کپی‌شده آن‌ها را ببندد باز می‌مانند.

# Toasts
perps-toast-task-created = وظیفه ایجاد شد
perps-toast-task-updated = وظیفه به‌روزرسانی شد
perps-toast-task-deleted = وظیفه حذف شد
perps-toast-task-paused = وظیفه متوقف شد
perps-toast-task-resumed = وظیفه از سر گرفته شد
perps-toast-mode-live = وظیفه برای معامله زنده فعال شد
perps-toast-mode-paper = وظیفه به حالت آزمایشی بازگشت
perps-toast-position-closed = پوزیشن بسته شد
perps-toast-position-close-pending = درخواست بستن ثبت شد
perps-toast-wallet-stored = کیف پول API ذخیره شد
perps-toast-wallet-removed = کیف پول API حذف شد
perps-toast-failed = درخواست ناموفق بود
perps-warning-open-positions = وظیفه هنوز پوزیشن باز دارد.
perps-request-failed = درخواست ناموفق بود.

# Dialog close buttons
perps-dialog-close =
    .aria-label = بستن
