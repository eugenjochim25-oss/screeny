# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API-кошелёк
perps-toolbar-add = Новая задача

# Summary chips
perps-chip-network = Сеть
perps-network-mainnet = Мейннет
perps-network-testnet = Тестнет
perps-chip-engine = Движок
perps-engine-running = Работает
perps-engine-stopped = Остановлен
perps-chip-tasks = Задачи
perps-chip-balance = Баланс
perps-chip-free-margin = Свободная маржа
perps-chip-account-mode = Режим счёта
perps-account-mode-unified = Унифицированный / Портфель
perps-account-mode-standard = Стандартный
perps-chip-positions = Открытые позиции
perps-chip-latency-p50 = Задержка p50
perps-chip-latency-p95 = Задержка p95

# Page notices
perps-load-failed = Не удалось загрузить данные перпсов
perps-notice-disabled-title = Копитрейдинг перпсов выключен
perps-notice-disabled-message = Сохранённые задачи отображаются, но ничего не копируется. Включите модуль в конфигурации, чтобы запустить движок.
perps-notice-stopped-title = Движок не работает
perps-notice-stopped-message = Сохранённые задачи отображаются, но пока движок остановлен, ничего не копируется.
perps-notice-guard-title = Поток рыночных данных прерван
perps-notice-guard-message = Новые сделки не копируются, пока поток снова не подключится.
perps-notice-account-title = Адрес аккаунта не настроен
perps-notice-account-message = Виртуальные задачи работают без аккаунта. Для боевой торговли нужен адрес аккаунта в конфигурации.

# Sections
perps-tasks-title = Задачи копирования
perps-positions-title = Открытые позиции
perps-fills-title = Последние исполнения

# Copy task table
perps-tasks-empty = Задач копирования пока нет
perps-col-name = Название
perps-col-wallet = Кошелёк
perps-col-markets = Рынки
perps-col-margin = Маржа
perps-col-leverage = Плечо
perps-col-min-size = Мин. размер
perps-col-slippage = Проскальзывание
perps-col-mode = Режим
perps-col-status = Статус
perps-col-open = Открытые
perps-col-actions = Действия
perps-status-copying = Копирует
perps-status-paused = На паузе
perps-action-pause = Приостановить
perps-action-resume = Возобновить
perps-action-arm = Включить боевой режим
perps-action-disarm = Вернуть в виртуальный режим

# Open position table
perps-positions-empty = Нет открытых позиций
perps-col-market = Рынок
perps-col-side = Сторона
perps-col-size = Размер
perps-col-entry = Вход
perps-col-mark = Марк. цена
perps-col-notional = Номинал
perps-col-pnl = P&L
perps-col-opened = Открыта
perps-side-long = Лонг
perps-side-short = Шорт
perps-action-close = Закрыть

# Fill table
perps-fills-empty = Исполнений пока нет
perps-col-time = Время
perps-col-price = Цена
perps-col-fee = Комиссия
perps-col-realized = Реализованный P&L
perps-side-buy = Покупка
perps-side-sell = Продажа

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Новая задача копирования
perps-editor-title-edit = Изменение задачи копирования
perps-editor-sub = Только BTC, ETH и SOL
perps-field-name = Название
perps-field-address = Адрес кошелька
perps-field-address-hint = 0x-адрес кошелька, который нужно копировать.
perps-field-coins = Рынки
perps-field-coins-hint = Через запятую, например BTC, ETH, SOL.
perps-field-margin = Маржа на сделку
perps-field-leverage = Макс. плечо
perps-field-min-size = Мин. размер сделки источника
perps-field-min-size-hint = Копируемая сделка должна быть не меньше этого размера.
perps-field-slippage = Проскальзывание входа
perps-field-close-slippage = Проскальзывание выхода
perps-editor-error-invalid = Заполните все поля. Плечо должно быть целым числом.

# Trading mode dialog
perps-mode-title = Режим торговли
perps-mode-arm-warning = Боевые задачи размещают реальные ордера с помощью сохранённого API-кошелька. Стоп-лосса и дневного лимита нет; позиция закрывается, когда её закрывает копируемый кошелёк.
perps-mode-phrase-label = Введите { $phrase } для подтверждения
perps-mode-arm = Включить боевой режим
perps-mode-disarm = Вернуть в виртуальный режим
perps-mode-disarm-text = Задача возвращается в виртуальный режим. Боевые позиции остаются открытыми, пока их не закроет копируемый кошелёк.
perps-mode-block-paused = Задача на паузе. Сначала возобновите её.
perps-mode-block-open-positions = У задачи есть открытые позиции. Сначала закройте их.
perps-mode-block-module-off = Модуль перпсов выключен.
perps-mode-block-account = Адрес аккаунта не настроен.
perps-mode-block-wallet = API-кошелёк не сохранён.
perps-mode-block-status = Статус модуля неизвестен. Перезагрузите страницу и повторите попытку.

# API wallet dialog
perps-wallet-title = API-кошелёк
perps-wallet-sub = Торгует от имени вашего аккаунта
perps-wallet-stored = Сохранённый кошелёк: { $address }
perps-wallet-missing = API-кошелёк не сохранён.
perps-wallet-key-label = Приватный ключ
perps-wallet-key-hint = Ключ отправляется один раз и больше не показывается. Он хранится на этом устройстве в зашифрованном виде.
perps-wallet-key-missing = Введите приватный ключ.
perps-wallet-locked = Боевая задача копирует. Приостановите её, прежде чем менять API-кошелёк.
perps-wallet-remove = Убрать кошелёк
perps-wallet-remove-title = Убрать API-кошелёк?
perps-wallet-remove-message = Боевые задачи больше не смогут размещать ордера, пока не будет сохранён новый API-кошелёк.

# Confirmations
perps-close-title = Закрыть эту позицию?
perps-close-message = { $side }-позиция { $coin } размером { $size } будет закрыта по рыночной цене.
perps-close-confirm = Закрыть позицию
perps-delete-title = Удалить эту задачу?
perps-delete-message = «{ $name }» удаляется вместе со своими настройками.
perps-pause-title = Приостановить эту задачу?
perps-pause-message = У «{ $name }» всё ещё есть открытые позиции. Они останутся открытыми, пока их не закроет копируемый кошелёк.

# Toasts
perps-toast-task-created = Задача создана
perps-toast-task-updated = Задача обновлена
perps-toast-task-deleted = Задача удалена
perps-toast-task-paused = Задача приостановлена
perps-toast-task-resumed = Задача возобновлена
perps-toast-mode-live = Задача переведена в боевой режим
perps-toast-mode-paper = Задача возвращена в виртуальный режим
perps-toast-position-closed = Позиция закрыта
perps-toast-position-close-pending = Закрытие запрошено
perps-toast-wallet-stored = API-кошелёк сохранён
perps-toast-wallet-removed = API-кошелёк убран
perps-toast-failed = Ошибка запроса
perps-warning-open-positions = У задачи всё ещё есть открытые позиции.
perps-request-failed = Не удалось выполнить запрос.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Закрыть
