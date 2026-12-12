use super::{localized_patch_value, Lang};

pub(super) fn lookup(lang: Lang, key: &str) -> Option<&'static str> {
    let values = match key {
        "Available RAM vs. before release" => [
            "الذاكرة المتاحة مقارنةً بما قبل التحرير",
            "Verfügbarer RAM im Vergleich zu vor der Freigabe",
            "RAM disponible par rapport à avant la libération",
            "RAM disponible respecto a antes de la liberación",
            "זיכרון פנוי לעומת המצב לפני השחרור",
            "मेमोरी खाली करने से पहले की तुलना में उपलब्ध रैम",
            "RAM tersedia dibandingkan sebelum dibebaskan",
            "RAM disponibile rispetto a prima della liberazione",
            "解放前と比べた空きメモリの変化",
            "메모리 확보 전 대비 가용 메모리 변화",
            "Beschikbaar RAM vergeleken met vóór het vrijmaken",
            "Zmiana ilości dostępnej pamięci RAM względem stanu sprzed zwolnienia",
            "Изменение объёма доступной ОЗУ относительно уровня до освобождения",
            "RAM ที่ใช้ได้เทียบกับก่อนคืนหน่วยความจำ",
            "Bellek boşaltılmadan öncesine göre kullanılabilir RAM",
            "Зміна обсягу доступної пам’яті порівняно зі станом до вивільнення",
            "RAM khả dụng so với trước khi giải phóng",
        ],
        "Change in system RAM use since release" => [
            "التغيّر في استخدام النظام للذاكرة منذ التحرير",
            "Änderung der RAM-Auslastung des Systems seit der Freigabe",
            "Évolution de la RAM utilisée par le système depuis la libération",
            "Cambio en el uso de RAM del sistema desde la liberación",
            "שינוי בשימוש בזיכרון המערכת מאז השחרור",
            "मेमोरी खाली करने के बाद से सिस्टम के रैम उपयोग में बदलाव",
            "Perubahan penggunaan RAM sistem sejak dibebaskan",
            "Variazione dell’uso della RAM di sistema dopo la liberazione",
            "解放後のシステムメモリ使用量の変化",
            "메모리 확보 후 시스템 메모리 사용량 변화",
            "Verandering in het RAM-gebruik van het systeem sinds het vrijmaken",
            "Zmiana użycia pamięci RAM w systemie od jej zwolnienia",
            "Изменение потребления ОЗУ системой после освобождения",
            "การเปลี่ยนแปลงการใช้ RAM ของระบบหลังคืนหน่วยความจำ",
            "Bellek boşaltıldıktan sonra sistem RAM kullanımındaki değişim",
            "Зміна використання оперативної пам’яті системою після вивільнення",
            "Thay đổi mức sử dụng RAM hệ thống kể từ khi giải phóng",
        ],
        _ => return None,
    };
    localized_patch_value(lang, values)
}
