# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = Portefeuille API
perps-toolbar-add = Nouvelle tâche

# Summary chips
perps-chip-network = Réseau
perps-network-mainnet = mainnet
perps-network-testnet = testnet
perps-chip-engine = Moteur
perps-engine-running = En marche
perps-engine-stopped = Arrêté
perps-chip-tasks = Tâches
perps-chip-balance = Solde
perps-chip-free-margin = Marge disponible
perps-chip-account-mode = Mode du compte
perps-account-mode-unified = Unifié / Portefeuille
perps-account-mode-standard = Standard
perps-chip-positions = Positions ouvertes
perps-chip-latency-p50 = Latence p50
perps-chip-latency-p95 = Latence p95

# Page notices
perps-load-failed = Impossible de charger les données perps
perps-notice-disabled-title = Le copy trading de perps est désactivé
perps-notice-disabled-message = Les tâches enregistrées sont listées, mais rien n'est copié. Activez le module dans la configuration pour démarrer le moteur.
perps-notice-stopped-title = Le moteur n'est pas en marche
perps-notice-stopped-message = Les tâches enregistrées sont listées, mais rien n'est copié tant que le moteur est arrêté.
perps-notice-guard-title = Le flux de marché est interrompu
perps-notice-guard-message = Les nouveaux trades ne sont pas copiés tant que le flux n'est pas reconnecté.
perps-notice-account-title = Aucune adresse de compte n'est configurée
perps-notice-account-message = Les tâches simulées fonctionnent sans compte. Le trading réel nécessite l'adresse du compte dans la configuration.

# Sections
perps-tasks-title = Tâches de copie
perps-positions-title = Positions ouvertes
perps-fills-title = Exécutions récentes

# Copy task table
perps-tasks-empty = Aucune tâche de copie pour le moment
perps-col-name = Nom
perps-col-wallet = Portefeuille
perps-col-markets = Marchés
perps-col-margin = Marge
perps-col-leverage = Levier
perps-col-min-size = Taille min.
perps-col-slippage = Slippage
perps-col-mode = Mode
perps-col-status = Statut
perps-col-open = Ouvertes
perps-col-actions = Actions
perps-status-copying = En copie
perps-status-paused = En pause
perps-action-pause = Mettre en pause
perps-action-resume = Reprendre
perps-action-arm = Armer le mode réel
perps-action-disarm = Repasser en simulé

# Open position table
perps-positions-empty = Aucune position ouverte
perps-col-market = Marché
perps-col-side = Sens
perps-col-size = Taille
perps-col-entry = Entrée
perps-col-mark = Valorisation
perps-col-notional = Notionnel
perps-col-pnl = P&L
perps-col-opened = Ouverte
perps-side-long = long
perps-side-short = short
perps-action-close = Clôturer

# Fill table
perps-fills-empty = Aucune exécution pour le moment
perps-col-time = Heure
perps-col-price = Prix
perps-col-fee = Frais
perps-col-realized = P&L réalisé
perps-side-buy = Achat
perps-side-sell = Vente

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Nouvelle tâche de copie
perps-editor-title-edit = Modifier la tâche de copie
perps-editor-sub = BTC, ETH et SOL uniquement
perps-field-name = Nom
perps-field-address = Adresse du portefeuille
perps-field-address-hint = L'adresse 0x du portefeuille à copier.
perps-field-coins = Marchés
perps-field-coins-hint = Séparés par des virgules, par exemple BTC, ETH, SOL.
perps-field-margin = Marge par trade
perps-field-leverage = Levier max.
perps-field-min-size = Taille min. de la source
perps-field-min-size-hint = Le trade copié doit atteindre au moins cette taille.
perps-field-slippage = Slippage d'entrée
perps-field-close-slippage = Slippage de sortie
perps-editor-error-invalid = Renseignez tous les champs. Le levier doit être un nombre entier.

# Trading mode dialog
perps-mode-title = Mode de trading
perps-mode-arm-warning = Les tâches en réel placent de vrais ordres avec le portefeuille API enregistré. Il n'y a ni stop loss ni limite journalière ; une position est clôturée quand le portefeuille copié la clôture.
perps-mode-phrase-label = Saisissez { $phrase } pour confirmer
perps-mode-arm = Armer le mode réel
perps-mode-disarm = Repasser en simulé
perps-mode-disarm-text = La tâche repasse en simulé. Les positions en réel restent ouvertes jusqu'à ce que le portefeuille copié les clôture.
perps-mode-block-paused = La tâche est en pause. Reprenez-la d'abord.
perps-mode-block-open-positions = La tâche a des positions ouvertes. Elles doivent d'abord être clôturées.
perps-mode-block-module-off = Le module perps est désactivé.
perps-mode-block-account = Aucune adresse de compte n'est configurée.
perps-mode-block-wallet = Aucun portefeuille API n'est enregistré.
perps-mode-block-status = L'état du module est inconnu. Actualisez la page et réessayez.

# API wallet dialog
perps-wallet-title = Portefeuille API
perps-wallet-sub = Effectue des trades pour votre compte
perps-wallet-stored = Portefeuille enregistré : { $address }
perps-wallet-missing = Aucun portefeuille API n'est enregistré.
perps-wallet-key-label = Clé privée
perps-wallet-key-hint = La clé est envoyée une seule fois et n'est plus affichée. Elle est stockée chiffrée sur cette machine.
perps-wallet-key-missing = Saisissez la clé privée.
perps-wallet-locked = Une tâche en réel est en train de copier. Mettez-la en pause avant de changer le portefeuille API.
perps-wallet-remove = Retirer le portefeuille
perps-wallet-remove-title = Retirer le portefeuille API ?
perps-wallet-remove-message = Les tâches en réel ne peuvent plus placer d'ordres tant qu'un nouveau portefeuille API n'est pas enregistré.

# Confirmations
perps-close-title = Clôturer cette position ?
perps-close-message = La position { $side } { $coin } de { $size } est clôturée au marché.
perps-close-confirm = Clôturer la position
perps-delete-title = Supprimer cette tâche ?
perps-delete-message = La tâche { $name } est supprimée avec ses réglages.
perps-pause-title = Mettre cette tâche en pause ?
perps-pause-message = La tâche { $name } a encore des positions ouvertes. Elles restent ouvertes jusqu'à ce que le portefeuille copié les clôture.

# Toasts
perps-toast-task-created = Tâche créée
perps-toast-task-updated = Tâche mise à jour
perps-toast-task-deleted = Tâche supprimée
perps-toast-task-paused = Tâche mise en pause
perps-toast-task-resumed = Tâche reprise
perps-toast-mode-live = Tâche armée pour le trading réel
perps-toast-mode-paper = Tâche repassée en simulé
perps-toast-position-closed = Position clôturée
perps-toast-position-close-pending = Clôture demandée
perps-toast-wallet-stored = Portefeuille API enregistré
perps-toast-wallet-removed = Portefeuille API retiré
perps-toast-failed = Échec de la requête
perps-warning-open-positions = La tâche a encore des positions ouvertes.
perps-request-failed = La requête a échoué.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Fermer
