# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API वॉलेट
perps-toolbar-add = नया टास्क

# Summary chips
perps-chip-network = नेटवर्क
perps-network-mainnet = मेननेट
perps-network-testnet = टेस्टनेट
perps-chip-engine = इंजन
perps-engine-running = चल रहा है
perps-engine-stopped = रुका हुआ
perps-chip-tasks = टास्क
perps-chip-balance = बैलेंस
perps-chip-free-margin = फ्री मार्जिन
perps-chip-account-mode = खाता मोड
perps-account-mode-unified = यूनिफाइड / पोर्टफोलियो
perps-account-mode-standard = स्टैंडर्ड
perps-chip-positions = खुली पोज़िशन
perps-chip-latency-p50 = लेटेंसी p50
perps-chip-latency-p95 = लेटेंसी p95

# Page notices
perps-load-failed = पर्प्स डेटा लोड नहीं हो सका
perps-notice-disabled-title = पर्प्स कॉपी ट्रेडिंग बंद है
perps-notice-disabled-message = सहेजे गए टास्क सूची में हैं, लेकिन कुछ भी कॉपी नहीं होता। इंजन शुरू करने के लिए कॉन्फ़िग में मॉड्यूल चालू करें।
perps-notice-stopped-title = इंजन नहीं चल रहा है
perps-notice-stopped-message = सहेजे गए टास्क सूची में हैं, लेकिन इंजन रुके रहने तक कुछ भी कॉपी नहीं होता।
perps-notice-guard-title = मार्केट स्ट्रीम बाधित है
perps-notice-guard-message = स्ट्रीम फिर से कनेक्ट होने तक नए ट्रेड कॉपी नहीं होते।
perps-notice-account-title = कोई अकाउंट एड्रेस कॉन्फ़िगर नहीं है
perps-notice-account-message = पेपर टास्क बिना अकाउंट के चलते हैं। लाइव ट्रेडिंग के लिए कॉन्फ़िग में अकाउंट एड्रेस चाहिए।

# Sections
perps-tasks-title = कॉपी टास्क
perps-positions-title = खुली पोज़िशन
perps-fills-title = हाल के फ़िल

# Copy task table
perps-tasks-empty = अभी कोई कॉपी टास्क नहीं
perps-col-name = नाम
perps-col-wallet = वॉलेट
perps-col-markets = मार्केट
perps-col-margin = मार्जिन
perps-col-leverage = लीवरेज
perps-col-min-size = न्यूनतम साइज़
perps-col-slippage = स्लिपेज
perps-col-mode = मोड
perps-col-status = स्थिति
perps-col-open = खुली
perps-col-actions = कार्रवाइयाँ
perps-status-copying = कॉपी कर रहा है
perps-status-paused = रोका गया
perps-action-pause = रोकें
perps-action-resume = फिर शुरू करें
perps-action-arm = लाइव सक्रिय करें
perps-action-disarm = पेपर पर लौटें

# Open position table
perps-positions-empty = कोई खुली पोज़िशन नहीं
perps-col-market = मार्केट
perps-col-side = साइड
perps-col-size = साइज़
perps-col-entry = एंट्री
perps-col-mark = मार्क
perps-col-notional = नोशनल
perps-col-pnl = लाभ-हानि
perps-col-opened = खोली गई
perps-side-long = लॉन्ग
perps-side-short = शॉर्ट
perps-action-close = बंद करें

# Fill table
perps-fills-empty = अभी कोई फ़िल नहीं
perps-col-time = समय
perps-col-price = प्राइस
perps-col-fee = फ़ीस
perps-col-realized = वास्तविक लाभ-हानि
perps-side-buy = खरीद
perps-side-sell = बिक्री

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = नया कॉपी टास्क
perps-editor-title-edit = कॉपी टास्क संपादित करें
perps-editor-sub = केवल BTC, ETH और SOL
perps-field-name = नाम
perps-field-address = वॉलेट एड्रेस
perps-field-address-hint = कॉपी किए जाने वाले वॉलेट का 0x एड्रेस।
perps-field-coins = मार्केट
perps-field-coins-hint = कॉमा से अलग किए, उदाहरण के लिए BTC, ETH, SOL।
perps-field-margin = प्रति ट्रेड मार्जिन
perps-field-leverage = अधिकतम लीवरेज
perps-field-min-size = स्रोत का न्यूनतम साइज़
perps-field-min-size-hint = कॉपी किया गया ट्रेड कम से कम इतना बड़ा होना चाहिए।
perps-field-slippage = एंट्री स्लिपेज
perps-field-close-slippage = एग्ज़िट स्लिपेज
perps-editor-error-invalid = हर फ़ील्ड भरें। लीवरेज पूर्ण संख्या होनी चाहिए।

# Trading mode dialog
perps-mode-title = ट्रेडिंग मोड
perps-mode-arm-warning = लाइव टास्क सहेजे गए API वॉलेट से असली ऑर्डर देते हैं। कोई स्टॉप लॉस और कोई दैनिक सीमा नहीं है; पोज़िशन तब बंद होती है जब कॉपी किया गया वॉलेट उसे बंद करता है।
perps-mode-phrase-label = पुष्टि करने के लिए { $phrase } टाइप करें
perps-mode-arm = लाइव सक्रिय करें
perps-mode-disarm = पेपर पर लौटें
perps-mode-disarm-text = टास्क वापस पेपर पर चला जाता है। लाइव पोज़िशन तब तक खुली रहती हैं जब तक कॉपी किया गया वॉलेट उन्हें बंद न कर दे।
perps-mode-block-paused = टास्क रोका गया है। पहले उसे फिर शुरू करें।
perps-mode-block-open-positions = टास्क की खुली पोज़िशन हैं। पहले उन्हें बंद करना होगा।
perps-mode-block-module-off = पर्प्स मॉड्यूल बंद है।
perps-mode-block-account = कोई अकाउंट एड्रेस कॉन्फ़िगर नहीं है।
perps-mode-block-wallet = कोई API वॉलेट सहेजा नहीं गया है।
perps-mode-block-status = मॉड्यूल की स्थिति अज्ञात है। पेज रीलोड करें और फिर कोशिश करें।

# API wallet dialog
perps-wallet-title = API वॉलेट
perps-wallet-sub = आपके अकाउंट की ओर से ट्रेड करता है
perps-wallet-stored = सहेजा गया वॉलेट: { $address }
perps-wallet-missing = कोई API वॉलेट सहेजा नहीं गया है।
perps-wallet-key-label = प्राइवेट की
perps-wallet-key-hint = की एक बार भेजी जाती है और दोबारा कभी नहीं दिखाई जाती। यह इसी मशीन पर एन्क्रिप्ट होकर सहेजी जाती है।
perps-wallet-key-missing = प्राइवेट की दर्ज करें।
perps-wallet-locked = एक लाइव टास्क कॉपी कर रहा है। API वॉलेट बदलने से पहले उसे रोकें।
perps-wallet-remove = वॉलेट निकालें
perps-wallet-remove-title = API वॉलेट निकालें?
perps-wallet-remove-message = नया API वॉलेट सहेजे जाने तक लाइव टास्क ऑर्डर नहीं दे सकेंगे।

# Confirmations
perps-close-title = यह पोज़िशन बंद करें?
perps-close-message = { $coin } की { $size } वाली { $side } पोज़िशन मार्केट भाव पर बंद हो जाएगी।
perps-close-confirm = पोज़िशन बंद करें
perps-delete-title = यह टास्क हटाएँ?
perps-delete-message = { $name } अपनी सेटिंग्स के साथ हटा दिया जाएगा।
perps-pause-title = यह टास्क रोकें?
perps-pause-message = { $name } की अब भी खुली पोज़िशन हैं। वे तब तक खुली रहेंगी जब तक कॉपी किया गया वॉलेट उन्हें बंद न कर दे।

# Toasts
perps-toast-task-created = टास्क बनाया गया
perps-toast-task-updated = टास्क अपडेट हुआ
perps-toast-task-deleted = टास्क हटाया गया
perps-toast-task-paused = टास्क रोका गया
perps-toast-task-resumed = टास्क फिर शुरू हुआ
perps-toast-mode-live = टास्क लाइव ट्रेडिंग के लिए सक्रिय किया गया
perps-toast-mode-paper = टास्क वापस पेपर पर
perps-toast-position-closed = पोज़िशन बंद हुई
perps-toast-position-close-pending = बंद करने का अनुरोध
perps-toast-wallet-stored = API वॉलेट सहेजा गया
perps-toast-wallet-removed = API वॉलेट निकाला गया
perps-toast-failed = अनुरोध विफल
perps-warning-open-positions = टास्क के पास अब भी खुली पोज़िशन हैं।
perps-request-failed = अनुरोध विफल रहा।

# Dialog close buttons
perps-dialog-close =
    .aria-label = बंद करें
