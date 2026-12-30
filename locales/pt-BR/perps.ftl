# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = Carteira de API
perps-toolbar-add = Nova tarefa

# Summary chips
perps-chip-network = Rede
perps-network-mainnet = mainnet
perps-network-testnet = testnet
perps-chip-engine = Motor
perps-engine-running = Em execução
perps-engine-stopped = Parado
perps-chip-tasks = Tarefas
perps-chip-balance = Saldo
perps-chip-free-margin = Margem livre
perps-chip-account-mode = Modo da conta
perps-account-mode-unified = Unificado / Carteira
perps-account-mode-standard = Padrão
perps-chip-positions = Posições abertas
perps-chip-latency-p50 = Latência p50
perps-chip-latency-p95 = Latência p95

# Page notices
perps-load-failed = Não foi possível carregar os dados de Perps
perps-notice-disabled-title = O copy trading de Perps está desligado
perps-notice-disabled-message = As tarefas armazenadas são listadas, mas nada é copiado. Ligue o módulo nas configurações para iniciar o motor.
perps-notice-stopped-title = O motor não está em execução
perps-notice-stopped-message = As tarefas armazenadas são listadas, mas nada é copiado enquanto o motor estiver parado.
perps-notice-guard-title = O stream de mercado está interrompido
perps-notice-guard-message = Novos trades não são copiados até o stream se conectar novamente.
perps-notice-account-title = Nenhum endereço de conta está configurado
perps-notice-account-message = Tarefas em Paper funcionam sem conta. O trading real precisa do endereço da conta nas configurações.

# Sections
perps-tasks-title = Tarefas de cópia
perps-positions-title = Posições abertas
perps-fills-title = Execuções recentes

# Copy task table
perps-tasks-empty = Nenhuma tarefa de cópia ainda
perps-col-name = Nome
perps-col-wallet = Carteira
perps-col-markets = Mercados
perps-col-margin = Margem
perps-col-leverage = Alavancagem
perps-col-min-size = Tamanho mín.
perps-col-slippage = Slippage
perps-col-mode = Modo
perps-col-status = Status
perps-col-open = Abertas
perps-col-actions = Ações
perps-status-copying = Copiando
perps-status-paused = Pausada
perps-action-pause = Pausar
perps-action-resume = Retomar
perps-action-arm = Armar modo real
perps-action-disarm = Voltar para Paper

# Open position table
perps-positions-empty = Nenhuma posição aberta
perps-col-market = Mercado
perps-col-side = Lado
perps-col-size = Tamanho
perps-col-entry = Entrada
perps-col-mark = Marcação
perps-col-notional = Nocional
perps-col-pnl = P&L
perps-col-opened = Aberta
perps-side-long = long
perps-side-short = short
perps-action-close = Fechar

# Fill table
perps-fills-empty = Nenhuma execução ainda
perps-col-time = Hora
perps-col-price = Preço
perps-col-fee = Taxa
perps-col-realized = P&L realizado
perps-side-buy = Compra
perps-side-sell = Venda

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Nova tarefa de cópia
perps-editor-title-edit = Editar tarefa de cópia
perps-editor-sub = Somente BTC, ETH e SOL
perps-field-name = Nome
perps-field-address = Endereço da carteira
perps-field-address-hint = O endereço 0x da carteira a copiar.
perps-field-coins = Mercados
perps-field-coins-hint = Separados por vírgula, por exemplo BTC, ETH, SOL.
perps-field-margin = Margem por trade
perps-field-leverage = Alavancagem máx.
perps-field-min-size = Tamanho mín. da origem
perps-field-min-size-hint = O trade copiado precisa ter pelo menos este tamanho.
perps-field-slippage = Slippage de entrada
perps-field-close-slippage = Slippage de saída
perps-editor-error-invalid = Preencha todos os campos. A alavancagem deve ser um número inteiro.

# Trading mode dialog
perps-mode-title = Modo de trading
perps-mode-arm-warning = As tarefas no modo real enviam ordens reais com a carteira de API armazenada. Não há stop loss nem limite diário; uma posição é fechada quando a carteira copiada a fecha.
perps-mode-phrase-label = Digite { $phrase } para confirmar
perps-mode-arm = Armar modo real
perps-mode-disarm = Voltar para Paper
perps-mode-disarm-text = A tarefa volta para Paper. As posições reais permanecem abertas até a carteira copiada fechá-las.
perps-mode-block-paused = A tarefa está pausada. Retome-a primeiro.
perps-mode-block-open-positions = A tarefa tem posições abertas. Elas precisam ser fechadas primeiro.
perps-mode-block-module-off = O módulo de Perps está desligado.
perps-mode-block-account = Nenhum endereço de conta está configurado.
perps-mode-block-wallet = Nenhuma carteira de API está armazenada.
perps-mode-block-status = O status do módulo é desconhecido. Recarregue a página e tente novamente.

# API wallet dialog
perps-wallet-title = Carteira de API
perps-wallet-sub = Negocia em nome da sua conta
perps-wallet-stored = Carteira armazenada: { $address }
perps-wallet-missing = Nenhuma carteira de API está armazenada.
perps-wallet-key-label = Chave privada
perps-wallet-key-hint = A chave é enviada uma única vez e nunca mais é exibida. Ela é armazenada criptografada neste computador.
perps-wallet-key-missing = Informe a chave privada.
perps-wallet-locked = Uma tarefa real está copiando. Pause-a antes de alterar a carteira de API.
perps-wallet-remove = Remover carteira
perps-wallet-remove-title = Remover a carteira de API?
perps-wallet-remove-message = As tarefas reais não podem mais enviar ordens até que uma nova carteira de API seja armazenada.

# Confirmations
perps-close-title = Fechar esta posição?
perps-close-message = A posição { $side } de { $coin } de { $size } é fechada a mercado.
perps-close-confirm = Fechar posição
perps-delete-title = Excluir esta tarefa?
perps-delete-message = A tarefa { $name } é excluída com suas configurações.
perps-pause-title = Pausar esta tarefa?
perps-pause-message = { $name } ainda tem posições abertas. Elas permanecem abertas até a carteira copiada fechá-las.

# Toasts
perps-toast-task-created = Tarefa criada
perps-toast-task-updated = Tarefa atualizada
perps-toast-task-deleted = Tarefa excluída
perps-toast-task-paused = Tarefa pausada
perps-toast-task-resumed = Tarefa retomada
perps-toast-mode-live = Tarefa armada para o modo real
perps-toast-mode-paper = Tarefa de volta ao Paper
perps-toast-position-closed = Posição fechada
perps-toast-position-close-pending = Fechamento solicitado
perps-toast-wallet-stored = Carteira de API armazenada
perps-toast-wallet-removed = Carteira de API removida
perps-toast-failed = Falha na requisição
perps-warning-open-positions = A tarefa ainda tem posições abertas.
perps-request-failed = A requisição falhou.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Fechar
