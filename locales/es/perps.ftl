# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = Billetera API
perps-toolbar-add = Nueva tarea

# Summary chips
perps-chip-network = Red
perps-network-mainnet = Mainnet
perps-network-testnet = Testnet
perps-chip-engine = Motor
perps-engine-running = En ejecución
perps-engine-stopped = Detenido
perps-chip-tasks = Tareas
perps-chip-balance = Saldo
perps-chip-free-margin = Margen libre
perps-chip-account-mode = Modo de cuenta
perps-account-mode-unified = Unificado / Cartera
perps-account-mode-standard = Estándar
perps-chip-positions = Posiciones abiertas
perps-chip-latency-p50 = Latencia p50
perps-chip-latency-p95 = Latencia p95

# Page notices
perps-load-failed = No se pudieron cargar los datos de perps
perps-notice-disabled-title = El copy trading de perps está desactivado
perps-notice-disabled-message = Se listan las tareas guardadas, pero no se copia nada. Activa el módulo en la configuración para iniciar el motor.
perps-notice-stopped-title = El motor no está en ejecución
perps-notice-stopped-message = Se listan las tareas guardadas, pero no se copia nada mientras el motor está detenido.
perps-notice-guard-title = El stream de mercado está interrumpido
perps-notice-guard-message = No se copian nuevas operaciones hasta que el stream vuelva a estar conectado.
perps-notice-account-title = No hay ninguna dirección de cuenta configurada
perps-notice-account-message = Las tareas simuladas funcionan sin cuenta. El trading en vivo necesita la dirección de la cuenta en la configuración.

# Sections
perps-tasks-title = Tareas de copia
perps-positions-title = Posiciones abiertas
perps-fills-title = Ejecuciones recientes

# Copy task table
perps-tasks-empty = Aún no hay tareas de copia
perps-col-name = Nombre
perps-col-wallet = Billetera
perps-col-markets = Mercados
perps-col-margin = Margen
perps-col-leverage = Apalancamiento
perps-col-min-size = Tamaño mín.
perps-col-slippage = Deslizamiento
perps-col-mode = Modo
perps-col-status = Estado
perps-col-open = Abiertas
perps-col-actions = Acciones
perps-status-copying = Copiando
perps-status-paused = En pausa
perps-action-pause = Pausar
perps-action-resume = Reanudar
perps-action-arm = Activar en vivo
perps-action-disarm = Volver a simulación

# Open position table
perps-positions-empty = No hay posiciones abiertas
perps-col-market = Mercado
perps-col-side = Lado
perps-col-size = Tamaño
perps-col-entry = Entrada
perps-col-mark = Marca
perps-col-notional = Nocional
perps-col-pnl = P&L
perps-col-opened = Abierta
perps-side-long = Long
perps-side-short = Short
perps-action-close = Cerrar

# Fill table
perps-fills-empty = Aún no hay ejecuciones
perps-col-time = Hora
perps-col-price = Precio
perps-col-fee = Comisión
perps-col-realized = P&L realizado
perps-side-buy = Compra
perps-side-sell = Venta

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Nueva tarea de copia
perps-editor-title-edit = Editar tarea de copia
perps-editor-sub = Solo BTC, ETH y SOL
perps-field-name = Nombre
perps-field-address = Dirección de la billetera
perps-field-address-hint = La dirección 0x de la billetera que se va a copiar.
perps-field-coins = Mercados
perps-field-coins-hint = Separados por comas, por ejemplo BTC, ETH, SOL.
perps-field-margin = Margen por operación
perps-field-leverage = Apalancamiento máximo
perps-field-min-size = Tamaño mínimo de la fuente
perps-field-min-size-hint = La operación copiada debe ser al menos de este tamaño.
perps-field-slippage = Deslizamiento de entrada
perps-field-close-slippage = Deslizamiento de salida
perps-editor-error-invalid = Rellena todos los campos. El apalancamiento debe ser un número entero.

# Trading mode dialog
perps-mode-title = Modo de trading
perps-mode-arm-warning = Las tareas en vivo colocan órdenes reales con la billetera API guardada. No hay stop loss ni límite diario; una posición se cierra cuando la billetera copiada la cierra.
perps-mode-phrase-label = Escribe { $phrase } para confirmar
perps-mode-arm = Activar en vivo
perps-mode-disarm = Volver a simulación
perps-mode-disarm-text = La tarea vuelve a simulación. Las posiciones en vivo siguen abiertas hasta que la billetera copiada las cierre.
perps-mode-block-paused = La tarea está en pausa. Reanúdala primero.
perps-mode-block-open-positions = La tarea tiene posiciones abiertas. Primero deben cerrarse.
perps-mode-block-module-off = El módulo de perps está desactivado.
perps-mode-block-account = No hay ninguna dirección de cuenta configurada.
perps-mode-block-wallet = No hay ninguna billetera API guardada.
perps-mode-block-status = El estado del módulo es desconocido. Recarga la página e inténtalo de nuevo.

# API wallet dialog
perps-wallet-title = Billetera API
perps-wallet-sub = Opera en nombre de tu cuenta
perps-wallet-stored = Billetera guardada: { $address }
perps-wallet-missing = No hay ninguna billetera API guardada.
perps-wallet-key-label = Clave privada
perps-wallet-key-hint = La clave se envía una sola vez y no vuelve a mostrarse. Se guarda cifrada en esta máquina.
perps-wallet-key-missing = Introduce la clave privada.
perps-wallet-locked = Una tarea en vivo está copiando. Paúsala antes de cambiar la billetera API.
perps-wallet-remove = Quitar billetera
perps-wallet-remove-title = ¿Quitar la billetera API?
perps-wallet-remove-message = Las tareas en vivo ya no pueden colocar órdenes hasta que se guarde una nueva billetera API.

# Confirmations
perps-close-title = ¿Cerrar esta posición?
perps-close-message = La posición { $side } de { $coin } con tamaño { $size } se cierra a mercado.
perps-close-confirm = Cerrar posición
perps-delete-title = ¿Eliminar esta tarea?
perps-delete-message = { $name } se elimina con sus ajustes.
perps-pause-title = ¿Pausar esta tarea?
perps-pause-message = { $name } aún tiene posiciones abiertas. Siguen abiertas hasta que la billetera copiada las cierre.

# Toasts
perps-toast-task-created = Tarea creada
perps-toast-task-updated = Tarea actualizada
perps-toast-task-deleted = Tarea eliminada
perps-toast-task-paused = Tarea pausada
perps-toast-task-resumed = Tarea reanudada
perps-toast-mode-live = Tarea activada en vivo
perps-toast-mode-paper = Tarea de vuelta en simulación
perps-toast-position-closed = Posición cerrada
perps-toast-position-close-pending = Cierre solicitado
perps-toast-wallet-stored = Billetera API guardada
perps-toast-wallet-removed = Billetera API eliminada
perps-toast-failed = Solicitud fallida
perps-warning-open-positions = La tarea aún tiene posiciones abiertas.
perps-request-failed = La solicitud falló.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Cerrar
