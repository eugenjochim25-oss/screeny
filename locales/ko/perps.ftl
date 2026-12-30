# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API 지갑
perps-toolbar-add = 새 작업

# Summary chips
perps-chip-network = 네트워크
perps-network-mainnet = 메인넷
perps-network-testnet = 테스트넷
perps-chip-engine = 엔진
perps-engine-running = 실행 중
perps-engine-stopped = 중지됨
perps-chip-tasks = 작업
perps-chip-balance = 잔고
perps-chip-free-margin = 여유 증거금
perps-chip-account-mode = 계좌 모드
perps-account-mode-unified = 유니파이드 / 포트폴리오
perps-account-mode-standard = 스탠다드
perps-chip-positions = 열린 포지션
perps-chip-latency-p50 = 지연 p50
perps-chip-latency-p95 = 지연 p95

# Page notices
perps-load-failed = 퍼프 데이터를 불러오지 못했습니다
perps-notice-disabled-title = 퍼프 카피 트레이딩이 꺼져 있습니다
perps-notice-disabled-message = 저장된 작업은 표시되지만 아무것도 카피되지 않습니다. 엔진을 시작하려면 설정에서 모듈을 켜세요.
perps-notice-stopped-title = 엔진이 실행 중이 아닙니다
perps-notice-stopped-message = 저장된 작업은 표시되지만 엔진이 중지된 동안에는 아무것도 카피되지 않습니다.
perps-notice-guard-title = 시장 스트림이 중단되었습니다
perps-notice-guard-message = 스트림이 다시 연결될 때까지 새 거래는 카피되지 않습니다.
perps-notice-account-title = 계정 주소가 설정되지 않았습니다
perps-notice-account-message = 모의 작업은 계정 없이 실행됩니다. 실거래에는 설정에 계정 주소가 필요합니다.

# Sections
perps-tasks-title = 카피 작업
perps-positions-title = 열린 포지션
perps-fills-title = 최근 체결

# Copy task table
perps-tasks-empty = 아직 카피 작업이 없습니다
perps-col-name = 이름
perps-col-wallet = 지갑
perps-col-markets = 시장
perps-col-margin = 증거금
perps-col-leverage = 레버리지
perps-col-min-size = 최소 규모
perps-col-slippage = 슬리피지
perps-col-mode = 모드
perps-col-status = 상태
perps-col-open = 보유 중
perps-col-actions = 작업
perps-status-copying = 카피 중
perps-status-paused = 일시 중지됨
perps-action-pause = 일시 중지
perps-action-resume = 재개
perps-action-arm = 실거래 활성화
perps-action-disarm = 모의로 전환

# Open position table
perps-positions-empty = 열린 포지션이 없습니다
perps-col-market = 시장
perps-col-side = 방향
perps-col-size = 규모
perps-col-entry = 진입
perps-col-mark = 평가가
perps-col-notional = 명목 금액
perps-col-pnl = 손익
perps-col-opened = 진입 시각
perps-side-long = 롱
perps-side-short = 숏
perps-action-close = 종료

# Fill table
perps-fills-empty = 아직 체결이 없습니다
perps-col-time = 시각
perps-col-price = 가격
perps-col-fee = 수수료
perps-col-realized = 실현 손익
perps-side-buy = 매수
perps-side-sell = 매도

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = 새 카피 작업
perps-editor-title-edit = 카피 작업 편집
perps-editor-sub = BTC, ETH, SOL만 지원합니다
perps-field-name = 이름
perps-field-address = 지갑 주소
perps-field-address-hint = 카피할 지갑의 0x 주소입니다.
perps-field-coins = 시장
perps-field-coins-hint = 쉼표로 구분합니다. 예: BTC, ETH, SOL.
perps-field-margin = 거래당 증거금
perps-field-leverage = 최대 레버리지
perps-field-min-size = 최소 원본 규모
perps-field-min-size-hint = 카피하는 거래의 규모가 최소한 이보다 커야 합니다.
perps-field-slippage = 진입 슬리피지
perps-field-close-slippage = 청산 슬리피지
perps-editor-error-invalid = 모든 항목을 입력하세요. 레버리지는 정수여야 합니다.

# Trading mode dialog
perps-mode-title = 거래 모드
perps-mode-arm-warning = 실거래 작업은 저장된 API 지갑으로 실제 주문을 냅니다. 손절매와 일일 한도가 없으며, 카피 대상 지갑이 포지션을 종료하면 함께 종료됩니다.
perps-mode-phrase-label = 확인하려면 { $phrase }를 입력하세요
perps-mode-arm = 실거래 활성화
perps-mode-disarm = 모의로 전환
perps-mode-disarm-text = 작업이 모의로 돌아갑니다. 실거래 포지션은 카피 대상 지갑이 종료할 때까지 열린 상태로 유지됩니다.
perps-mode-block-paused = 작업이 일시 중지되었습니다. 먼저 재개하세요.
perps-mode-block-open-positions = 작업에 열린 포지션이 있습니다. 먼저 종료해야 합니다.
perps-mode-block-module-off = 퍼프 모듈이 꺼져 있습니다.
perps-mode-block-account = 계정 주소가 설정되지 않았습니다.
perps-mode-block-wallet = 저장된 API 지갑이 없습니다.
perps-mode-block-status = 모듈 상태를 알 수 없습니다. 페이지를 새로고침한 후 다시 시도하세요.

# API wallet dialog
perps-wallet-title = API 지갑
perps-wallet-sub = 내 계정을 대신해 거래합니다
perps-wallet-stored = 저장된 지갑: { $address }
perps-wallet-missing = 저장된 API 지갑이 없습니다.
perps-wallet-key-label = 개인 키
perps-wallet-key-hint = 키는 한 번만 전송되며 다시 표시되지 않습니다. 이 기기에 암호화되어 저장됩니다.
perps-wallet-key-missing = 개인 키를 입력하세요.
perps-wallet-locked = 실거래 작업이 카피 중입니다. API 지갑을 변경하기 전에 일시 중지하세요.
perps-wallet-remove = 지갑 제거
perps-wallet-remove-title = API 지갑을 제거하시겠습니까?
perps-wallet-remove-message = 새 API 지갑을 저장할 때까지 실거래 작업은 주문을 낼 수 없습니다.

# Confirmations
perps-close-title = 이 포지션을 종료하시겠습니까?
perps-close-message = { $size } 규모의 { $side } { $coin } 포지션을 시장가로 종료합니다.
perps-close-confirm = 포지션 종료
perps-delete-title = 이 작업을 삭제하시겠습니까?
perps-delete-message = "{ $name }" 작업이 설정과 함께 삭제됩니다.
perps-pause-title = 이 작업을 일시 중지하시겠습니까?
perps-pause-message = "{ $name }" 작업에 아직 열린 포지션이 있습니다. 카피 대상 지갑이 종료할 때까지 열린 상태로 유지됩니다.

# Toasts
perps-toast-task-created = 작업을 만들었습니다
perps-toast-task-updated = 작업을 업데이트했습니다
perps-toast-task-deleted = 작업을 삭제했습니다
perps-toast-task-paused = 작업을 일시 중지했습니다
perps-toast-task-resumed = 작업을 재개했습니다
perps-toast-mode-live = 작업을 실거래로 활성화했습니다
perps-toast-mode-paper = 작업을 모의로 전환했습니다
perps-toast-position-closed = 포지션을 종료했습니다
perps-toast-position-close-pending = 종료를 요청했습니다
perps-toast-wallet-stored = API 지갑을 저장했습니다
perps-toast-wallet-removed = API 지갑을 제거했습니다
perps-toast-failed = 요청 실패
perps-warning-open-positions = 작업에 아직 열린 포지션이 있습니다.
perps-request-failed = 요청에 실패했습니다.

# Dialog close buttons
perps-dialog-close =
    .aria-label = 닫기
