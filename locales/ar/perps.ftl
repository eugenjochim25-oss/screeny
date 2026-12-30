# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = محفظة API
perps-toolbar-add = مهمة جديدة

# Summary chips
perps-chip-network = الشبكة
perps-network-mainnet = الشبكة الرئيسية
perps-network-testnet = الشبكة الاختبارية
perps-chip-engine = المحرك
perps-engine-running = قيد التشغيل
perps-engine-stopped = متوقف
perps-chip-tasks = المهام
perps-chip-balance = الرصيد
perps-chip-free-margin = الهامش الحر
perps-chip-account-mode = وضع الحساب
perps-account-mode-unified = موحّد / محفظة
perps-account-mode-standard = قياسي
perps-chip-positions = المراكز المفتوحة
perps-chip-latency-p50 = زمن الاستجابة p50
perps-chip-latency-p95 = زمن الاستجابة p95

# Page notices
perps-load-failed = تعذّر تحميل بيانات العقود الدائمة
perps-notice-disabled-title = نسخ تداول العقود الدائمة معطّل
perps-notice-disabled-message = تُعرض المهام المحفوظة، لكن لا يُنسخ شيء. فعّل الوحدة من الإعدادات لتشغيل المحرك.
perps-notice-stopped-title = المحرك متوقف
perps-notice-stopped-message = تُعرض المهام المحفوظة، لكن لا يُنسخ شيء ما دام المحرك متوقفًا.
perps-notice-guard-title = تدفق السوق منقطع
perps-notice-guard-message = لا تُنسخ الصفقات الجديدة حتى يعود الاتصال بالتدفق.
perps-notice-account-title = لم يتم ضبط عنوان حساب
perps-notice-account-message = تعمل المهام التجريبية دون حساب. يحتاج التداول الحي إلى عنوان الحساب في الإعدادات.

# Sections
perps-tasks-title = مهام النسخ
perps-positions-title = المراكز المفتوحة
perps-fills-title = أحدث عمليات التنفيذ

# Copy task table
perps-tasks-empty = لا توجد مهام نسخ بعد
perps-col-name = الاسم
perps-col-wallet = المحفظة
perps-col-markets = الأسواق
perps-col-margin = الهامش
perps-col-leverage = الرافعة
perps-col-min-size = أدنى حجم
perps-col-slippage = الانزلاق السعري
perps-col-mode = الوضع
perps-col-status = الحالة
perps-col-open = المفتوحة
perps-col-actions = الإجراءات
perps-status-copying = قيد النسخ
perps-status-paused = متوقف مؤقتًا
perps-action-pause = إيقاف مؤقت
perps-action-resume = استئناف
perps-action-arm = تفعيل التداول الحي
perps-action-disarm = العودة إلى التجريبي

# Open position table
perps-positions-empty = لا توجد مراكز مفتوحة
perps-col-market = السوق
perps-col-side = الاتجاه
perps-col-size = الحجم
perps-col-entry = الدخول
perps-col-mark = السعر الحالي
perps-col-notional = القيمة الاسمية
perps-col-pnl = الأرباح والخسائر
perps-col-opened = وقت الفتح
perps-side-long = شراء
perps-side-short = بيع
perps-action-close = إغلاق

# Fill table
perps-fills-empty = لا توجد عمليات تنفيذ بعد
perps-col-time = الوقت
perps-col-price = السعر
perps-col-fee = الرسوم
perps-col-realized = الأرباح والخسائر المحققة
perps-side-buy = شراء
perps-side-sell = بيع

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = مهمة نسخ جديدة
perps-editor-title-edit = تعديل مهمة النسخ
perps-editor-sub = BTC وETH وSOL فقط
perps-field-name = الاسم
perps-field-address = عنوان المحفظة
perps-field-address-hint = عنوان 0x للمحفظة المراد نسخها.
perps-field-coins = الأسواق
perps-field-coins-hint = مفصولة بفواصل، مثل BTC وETH وSOL.
perps-field-margin = الهامش لكل صفقة
perps-field-leverage = أقصى رافعة مالية
perps-field-min-size = أدنى حجم لصفقة المصدر
perps-field-min-size-hint = يجب ألا تقل الصفقة المنسوخة عن هذا الحجم.
perps-field-slippage = الانزلاق السعري عند الدخول
perps-field-close-slippage = الانزلاق السعري عند الخروج
perps-editor-error-invalid = املأ كل الحقول. يجب أن تكون الرافعة المالية عددًا صحيحًا.

# Trading mode dialog
perps-mode-title = وضع التداول
perps-mode-arm-warning = تضع المهام الحية أوامر حقيقية بمحفظة API المحفوظة. لا يوجد وقف خسارة ولا حد يومي؛ ويُغلق المركز عندما تغلقه المحفظة المنسوخة.
perps-mode-phrase-label = اكتب { $phrase } للتأكيد
perps-mode-arm = تفعيل التداول الحي
perps-mode-disarm = العودة إلى التجريبي
perps-mode-disarm-text = تعود المهمة إلى التجريبي. تبقى المراكز الحية مفتوحة حتى تغلقها المحفظة المنسوخة.
perps-mode-block-paused = المهمة متوقفة مؤقتًا. استأنفها أولًا.
perps-mode-block-open-positions = لدى المهمة مراكز مفتوحة. يجب إغلاقها أولًا.
perps-mode-block-module-off = وحدة العقود الدائمة معطّلة.
perps-mode-block-account = لم يتم ضبط عنوان حساب.
perps-mode-block-wallet = لا توجد محفظة API محفوظة.
perps-mode-block-status = حالة الوحدة غير معروفة. أعد تحميل الصفحة وحاول مرة أخرى.

# API wallet dialog
perps-wallet-title = محفظة API
perps-wallet-sub = تتداول نيابةً عن حسابك
perps-wallet-stored = المحفظة المحفوظة: { $address }
perps-wallet-missing = لا توجد محفظة API محفوظة.
perps-wallet-key-label = المفتاح الخاص
perps-wallet-key-hint = يُرسل المفتاح مرة واحدة ولا يُعرض مجددًا. ويُحفظ مشفّرًا على هذا الجهاز.
perps-wallet-key-missing = أدخل المفتاح الخاص.
perps-wallet-locked = هناك مهمة حية تنسخ. أوقفها مؤقتًا قبل تغيير محفظة API.
perps-wallet-remove = إزالة المحفظة
perps-wallet-remove-title = إزالة محفظة API؟
perps-wallet-remove-message = لن تتمكن المهام الحية من وضع أوامر حتى تُحفظ محفظة API جديدة.

# Confirmations
perps-close-title = إغلاق هذا المركز؟
perps-close-message = يُغلق مركز { $side } { $coin } بحجم { $size } بسعر السوق.
perps-close-confirm = إغلاق المركز
perps-delete-title = حذف هذه المهمة؟
perps-delete-message = تُحذف المهمة «{ $name }» مع إعداداتها.
perps-pause-title = إيقاف هذه المهمة مؤقتًا؟
perps-pause-message = لا تزال لدى المهمة «{ $name }» مراكز مفتوحة. تبقى مفتوحة حتى تغلقها المحفظة المنسوخة.

# Toasts
perps-toast-task-created = تم إنشاء المهمة
perps-toast-task-updated = تم تحديث المهمة
perps-toast-task-deleted = تم حذف المهمة
perps-toast-task-paused = تم إيقاف المهمة مؤقتًا
perps-toast-task-resumed = تم استئناف المهمة
perps-toast-mode-live = تم تفعيل المهمة للتداول الحي
perps-toast-mode-paper = عادت المهمة إلى التجريبي
perps-toast-position-closed = تم إغلاق المركز
perps-toast-position-close-pending = طُلب الإغلاق
perps-toast-wallet-stored = تم حفظ محفظة API
perps-toast-wallet-removed = تمت إزالة محفظة API
perps-toast-failed = فشل الطلب
perps-warning-open-positions = لا تزال لدى المهمة مراكز مفتوحة.
perps-request-failed = فشل الطلب.

# Dialog close buttons
perps-dialog-close =
    .aria-label = إغلاق
