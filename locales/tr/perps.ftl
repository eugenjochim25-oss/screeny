# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API cüzdanı
perps-toolbar-add = Yeni görev

# Summary chips
perps-chip-network = Ağ
perps-network-mainnet = Mainnet
perps-network-testnet = Testnet
perps-chip-engine = Motor
perps-engine-running = Çalışıyor
perps-engine-stopped = Durduruldu
perps-chip-tasks = Görevler
perps-chip-balance = Bakiye
perps-chip-free-margin = Serbest marj
perps-chip-account-mode = Hesap modu
perps-account-mode-unified = Birleşik / Portföy
perps-account-mode-standard = Standart
perps-chip-positions = Açık pozisyonlar
perps-chip-latency-p50 = Gecikme p50
perps-chip-latency-p95 = Gecikme p95

# Page notices
perps-load-failed = Perps verileri yüklenemedi
perps-notice-disabled-title = Perps kopya işlemi kapalı
perps-notice-disabled-message = Kayıtlı görevler listelenir, ancak hiçbir şey kopyalanmaz. Motoru başlatmak için modülü yapılandırmada açın.
perps-notice-stopped-title = Motor çalışmıyor
perps-notice-stopped-message = Kayıtlı görevler listelenir, ancak motor durdurulmuşken hiçbir şey kopyalanmaz.
perps-notice-guard-title = Piyasa akışı kesintiye uğradı
perps-notice-guard-message = Akış yeniden bağlanana kadar yeni işlemler kopyalanmaz.
perps-notice-account-title = Hesap adresi yapılandırılmamış
perps-notice-account-message = Sanal görevler hesap olmadan çalışır. Canlı işlem için yapılandırmada hesap adresi gerekir.

# Sections
perps-tasks-title = Kopyalama görevleri
perps-positions-title = Açık pozisyonlar
perps-fills-title = Son dolumlar

# Copy task table
perps-tasks-empty = Henüz kopyalama görevi yok
perps-col-name = Ad
perps-col-wallet = Cüzdan
perps-col-markets = Piyasalar
perps-col-margin = Marj
perps-col-leverage = Kaldıraç
perps-col-min-size = Min. boyut
perps-col-slippage = Kayma
perps-col-mode = Mod
perps-col-status = Durum
perps-col-open = Açık
perps-col-actions = İşlemler
perps-status-copying = Kopyalıyor
perps-status-paused = Duraklatıldı
perps-action-pause = Duraklat
perps-action-resume = Sürdür
perps-action-arm = Canlıyı etkinleştir
perps-action-disarm = Sanala dön

# Open position table
perps-positions-empty = Açık pozisyon yok
perps-col-market = Piyasa
perps-col-side = Yön
perps-col-size = Boyut
perps-col-entry = Giriş
perps-col-mark = Güncel
perps-col-notional = Nominal
perps-col-pnl = K/Z
perps-col-opened = Açılış
perps-side-long = Long
perps-side-short = Short
perps-action-close = Kapat

# Fill table
perps-fills-empty = Henüz dolum yok
perps-col-time = Zaman
perps-col-price = Fiyat
perps-col-fee = Ücret
perps-col-realized = Gerçekleşmiş K/Z
perps-side-buy = Alım
perps-side-sell = Satım

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Yeni kopyalama görevi
perps-editor-title-edit = Kopyalama görevini düzenle
perps-editor-sub = Yalnızca BTC, ETH ve SOL
perps-field-name = Ad
perps-field-address = Cüzdan adresi
perps-field-address-hint = Kopyalanacak cüzdanın 0x adresi.
perps-field-coins = Piyasalar
perps-field-coins-hint = Virgülle ayrılmış, örneğin BTC, ETH, SOL.
perps-field-margin = İşlem başına marj
perps-field-leverage = Maks. kaldıraç
perps-field-min-size = Min. kaynak boyutu
perps-field-min-size-hint = Kopyalanan işlem en az bu kadar büyük olmalıdır.
perps-field-slippage = Giriş kayması
perps-field-close-slippage = Çıkış kayması
perps-editor-error-invalid = Tüm alanları doldurun. Kaldıraç tam sayı olmalıdır.

# Trading mode dialog
perps-mode-title = İşlem modu
perps-mode-arm-warning = Canlı görevler, kayıtlı API cüzdanıyla gerçek emirler verir. Zarar durdurma ve günlük limit yoktur; kopyalanan cüzdan kapattığında pozisyon kapatılır.
perps-mode-phrase-label = Onaylamak için { $phrase } yazın
perps-mode-arm = Canlıyı etkinleştir
perps-mode-disarm = Sanala dön
perps-mode-disarm-text = Görev sanala döner. Canlı pozisyonlar, kopyalanan cüzdan kapatana kadar açık kalır.
perps-mode-block-paused = Görev duraklatılmış. Önce sürdürün.
perps-mode-block-open-positions = Görevin açık pozisyonları var. Önce bunlar kapatılmalı.
perps-mode-block-module-off = Perps modülü kapalı.
perps-mode-block-account = Hesap adresi yapılandırılmamış.
perps-mode-block-wallet = Kayıtlı API cüzdanı yok.
perps-mode-block-status = Modül durumu bilinmiyor. Sayfayı yenileyip tekrar deneyin.

# API wallet dialog
perps-wallet-title = API cüzdanı
perps-wallet-sub = Hesabınız adına işlem yapar
perps-wallet-stored = Kayıtlı cüzdan: { $address }
perps-wallet-missing = Kayıtlı API cüzdanı yok.
perps-wallet-key-label = Özel anahtar
perps-wallet-key-hint = Anahtar bir kez gönderilir ve bir daha gösterilmez. Bu cihazda şifrelenmiş olarak saklanır.
perps-wallet-key-missing = Özel anahtarı girin.
perps-wallet-locked = Bir canlı görev kopyalıyor. API cüzdanını değiştirmeden önce onu duraklatın.
perps-wallet-remove = Cüzdanı kaldır
perps-wallet-remove-title = API cüzdanı kaldırılsın mı?
perps-wallet-remove-message = Yeni bir API cüzdanı kaydedilene kadar canlı görevler emir veremez.

# Confirmations
perps-close-title = Bu pozisyon kapatılsın mı?
perps-close-message = { $size } büyüklüğündeki { $side } { $coin } pozisyonu piyasa fiyatından kapatılır.
perps-close-confirm = Pozisyonu kapat
perps-delete-title = Bu görev silinsin mi?
perps-delete-message = { $name } görevi ayarlarıyla birlikte silinir.
perps-pause-title = Bu görev duraklatılsın mı?
perps-pause-message = { $name } görevinin hâlâ açık pozisyonları var. Kopyalanan cüzdan kapatana kadar açık kalırlar.

# Toasts
perps-toast-task-created = Görev oluşturuldu
perps-toast-task-updated = Görev güncellendi
perps-toast-task-deleted = Görev silindi
perps-toast-task-paused = Görev duraklatıldı
perps-toast-task-resumed = Görev sürdürüldü
perps-toast-mode-live = Görev canlı işlem için etkinleştirildi
perps-toast-mode-paper = Görev sanala döndü
perps-toast-position-closed = Pozisyon kapatıldı
perps-toast-position-close-pending = Kapatma istendi
perps-toast-wallet-stored = API cüzdanı kaydedildi
perps-toast-wallet-removed = API cüzdanı kaldırıldı
perps-toast-failed = İstek başarısız
perps-warning-open-positions = Görevin hâlâ açık pozisyonları var.
perps-request-failed = İstek başarısız oldu.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Kapat
