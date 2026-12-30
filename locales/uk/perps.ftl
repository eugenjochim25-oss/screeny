# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API-гаманець
perps-toolbar-add = Нове завдання

# Summary chips
perps-chip-network = Мережа
perps-network-mainnet = Мейннет
perps-network-testnet = Тестнет
perps-chip-engine = Рушій
perps-engine-running = Працює
perps-engine-stopped = Зупинено
perps-chip-tasks = Завдання
perps-chip-balance = Баланс
perps-chip-free-margin = Вільна маржа
perps-chip-account-mode = Режим рахунку
perps-account-mode-unified = Уніфікований / Портфель
perps-account-mode-standard = Стандартний
perps-chip-positions = Відкриті позиції
perps-chip-latency-p50 = Затримка p50
perps-chip-latency-p95 = Затримка p95

# Page notices
perps-load-failed = Не вдалося завантажити дані перпсів
perps-notice-disabled-title = Копітрейдинг перпсів вимкнено
perps-notice-disabled-message = Збережені завдання показано, але нічого не копіюється. Увімкніть модуль у конфігурації, щоб запустити рушій.
perps-notice-stopped-title = Рушій не працює
perps-notice-stopped-message = Збережені завдання показано, але доки рушій зупинено, нічого не копіюється.
perps-notice-guard-title = Потік ринкових даних перервано
perps-notice-guard-message = Нові угоди не копіюватимуться, доки потік знову не підключиться.
perps-notice-account-title = Адресу облікового запису не налаштовано
perps-notice-account-message = Віртуальні завдання працюють без облікового запису. Для реальної торгівлі потрібна адреса облікового запису в конфігурації.

# Sections
perps-tasks-title = Копі-завдання
perps-positions-title = Відкриті позиції
perps-fills-title = Останні виконання

# Copy task table
perps-tasks-empty = Копі-завдань ще немає
perps-col-name = Назва
perps-col-wallet = Гаманець
perps-col-markets = Ринки
perps-col-margin = Маржа
perps-col-leverage = Плече
perps-col-min-size = Мін. розмір
perps-col-slippage = Проковзування
perps-col-mode = Режим
perps-col-status = Стан
perps-col-open = Відкриті
perps-col-actions = Дії
perps-status-copying = Копіює
perps-status-paused = Призупинено
perps-action-pause = Призупинити
perps-action-resume = Відновити
perps-action-arm = Активувати реальну торгівлю
perps-action-disarm = Повернути у віртуальний режим

# Open position table
perps-positions-empty = Немає відкритих позицій
perps-col-market = Ринок
perps-col-side = Сторона
perps-col-size = Розмір
perps-col-entry = Вхід
perps-col-mark = Марк
perps-col-notional = Номінал
perps-col-pnl = Прибуток/збиток
perps-col-opened = Відкрито
perps-side-long = Лонг
perps-side-short = Шорт
perps-action-close = Закрити

# Fill table
perps-fills-empty = Виконань ще немає
perps-col-time = Час
perps-col-price = Ціна
perps-col-fee = Комісія
perps-col-realized = Реалізований прибуток/збиток
perps-side-buy = Купівля
perps-side-sell = Продаж

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Нове копі-завдання
perps-editor-title-edit = Редагування копі-завдання
perps-editor-sub = Лише BTC, ETH і SOL
perps-field-name = Назва
perps-field-address = Адреса гаманця
perps-field-address-hint = 0x-адреса гаманця, який потрібно копіювати.
perps-field-coins = Ринки
perps-field-coins-hint = Через кому, наприклад BTC, ETH, SOL.
perps-field-margin = Маржа на угоду
perps-field-leverage = Макс. плече
perps-field-min-size = Мін. розмір джерела
perps-field-min-size-hint = Скопійована угода має бути щонайменше такого розміру.
perps-field-slippage = Проковзування входу
perps-field-close-slippage = Проковзування виходу
perps-editor-error-invalid = Заповніть усі поля. Плече має бути цілим числом.

# Trading mode dialog
perps-mode-title = Режим торгівлі
perps-mode-arm-warning = Реальні завдання розміщують справжні ордери через збережений API-гаманець. Стоп-лосу й денного ліміту немає; позиція закривається, коли її закриває скопійований гаманець.
perps-mode-phrase-label = Введіть { $phrase } для підтвердження
perps-mode-arm = Активувати реальну торгівлю
perps-mode-disarm = Повернути у віртуальний режим
perps-mode-disarm-text = Завдання повертається у віртуальний режим. Реальні позиції залишаються відкритими, доки їх не закриє скопійований гаманець.
perps-mode-block-paused = Завдання призупинено. Спершу відновіть його.
perps-mode-block-open-positions = Завдання має відкриті позиції. Спершу їх потрібно закрити.
perps-mode-block-module-off = Модуль перпсів вимкнено.
perps-mode-block-account = Адресу облікового запису не налаштовано.
perps-mode-block-wallet = API-гаманець не збережено.
perps-mode-block-status = Стан модуля невідомий. Перезавантажте сторінку й повторіть спробу.

# API wallet dialog
perps-wallet-title = API-гаманець
perps-wallet-sub = Торгує від імені вашого облікового запису
perps-wallet-stored = Збережений гаманець: { $address }
perps-wallet-missing = API-гаманець не збережено.
perps-wallet-key-label = Приватний ключ
perps-wallet-key-hint = Ключ надсилається один раз і більше не показується. Він зберігається зашифрованим на цій машині.
perps-wallet-key-missing = Введіть приватний ключ.
perps-wallet-locked = Реальне завдання копіює. Призупиніть його, перш ніж змінювати API-гаманець.
perps-wallet-remove = Прибрати гаманець
perps-wallet-remove-title = Прибрати API-гаманець?
perps-wallet-remove-message = Реальні завдання більше не зможуть розміщувати ордери, доки не буде збережено новий API-гаманець.

# Confirmations
perps-close-title = Закрити цю позицію?
perps-close-message = { $side }-позицію { $coin } розміром { $size } буде закрито за ринковою ціною.
perps-close-confirm = Закрити позицію
perps-delete-title = Видалити це завдання?
perps-delete-message = { $name } буде видалено разом із налаштуваннями.
perps-pause-title = Призупинити це завдання?
perps-pause-message = { $name } досі має відкриті позиції. Вони залишаться відкритими, доки їх не закриє скопійований гаманець.

# Toasts
perps-toast-task-created = Завдання створено
perps-toast-task-updated = Завдання оновлено
perps-toast-task-deleted = Завдання видалено
perps-toast-task-paused = Завдання призупинено
perps-toast-task-resumed = Завдання відновлено
perps-toast-mode-live = Завдання активовано для реальної торгівлі
perps-toast-mode-paper = Завдання повернено у віртуальний режим
perps-toast-position-closed = Позицію закрито
perps-toast-position-close-pending = Закриття запитано
perps-toast-wallet-stored = API-гаманець збережено
perps-toast-wallet-removed = API-гаманець прибрано
perps-toast-failed = Запит не вдався
perps-warning-open-positions = Завдання досі має відкриті позиції.
perps-request-failed = Запит не вдався.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Закрити
