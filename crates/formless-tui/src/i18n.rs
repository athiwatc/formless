//! UI strings by language (SPEC §10.8). The catalog is keyed by the
//! English text, so a string is translated by wrapping it in [`tr`] and
//! adding a row to a language's table; anything not in the table shows in
//! English. `tui.language` picks the language: `auto` follows the
//! system locale (`LC_ALL`, `LC_MESSAGES`, `LANG`).

use icu_collator::{Collator, CollatorBorrowed};
use icu_decimal::{
    input::{Decimal, FloatPrecision},
    options::GroupingStrategy,
    DecimalFormatter,
};
use icu_locale_core::{locale, Locale};
use std::cmp::Ordering;
#[cfg(not(test))]
use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En = 0,
    Th = 1,
}

#[derive(Clone, Copy, Default)]
enum UiLocale {
    #[default]
    En = 0,
    Th = 1,
    De = 2,
}

impl UiLocale {
    const fn tag(self) -> Locale {
        match self {
            Self::En => locale!("en-US-u-nu-latn"),
            Self::Th => locale!("th-TH-u-nu-latn"),
            Self::De => locale!("de-DE-u-nu-latn"),
        }
    }

    const fn language(self) -> Lang {
        match self {
            Self::Th => Lang::Th,
            Self::En | Self::De => Lang::En,
        }
    }
}

/// Languages with a catalog, as `tui.language` values.
pub const LANGUAGES: &[&str] = &["auto", "en", "th"];

#[cfg(not(test))]
static CURRENT: AtomicU8 = AtomicU8::new(0);

fn resolve_locale(setting: &str) -> UiLocale {
    let system = || {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .find(|v| !v.trim().is_empty())
            .unwrap_or_default()
    };
    select_locale(setting, system)
}

fn select_locale(setting: &str, system: impl FnOnce() -> String) -> UiLocale {
    let setting = setting.trim();
    let automatic = setting.is_empty() || setting.eq_ignore_ascii_case("auto");
    let locale = if automatic {
        system()
    } else {
        setting.to_owned()
    };
    match locale
        .trim()
        .split(['-', '_', '.', '@'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "th" => UiLocale::Th,
        "de" if automatic => UiLocale::De,
        _ => UiLocale::En,
    }
}

pub fn set(setting: &str) {
    let locale = resolve_locale(setting);
    #[cfg(test)]
    CURRENT.set(locale);
    #[cfg(not(test))]
    CURRENT.store(locale as u8, AtomicOrdering::Relaxed);
}

thread_local! {
    static FORMATTERS: [Formatters; 3] = [UiLocale::En, UiLocale::Th, UiLocale::De].map(Formatters::new);
    #[cfg(test)]
    static CURRENT: std::cell::Cell<UiLocale> = const { std::cell::Cell::new(UiLocale::En) };
}

/// Run `f` with `lang` on this thread only (tests).
#[cfg(test)]
pub fn with_lang<T>(lang: Lang, f: impl FnOnce() -> T) -> T {
    with_locale(
        match lang {
            Lang::En => UiLocale::En,
            Lang::Th => UiLocale::Th,
        },
        f,
    )
}

#[cfg(test)]
fn with_locale<T>(locale: UiLocale, f: impl FnOnce() -> T) -> T {
    CURRENT.with(|current| {
        let old = current.replace(locale);
        let out = f();
        current.set(old);
        out
    })
}

pub fn current() -> Lang {
    current_locale().language()
}

fn current_locale() -> UiLocale {
    #[cfg(test)]
    {
        CURRENT.get()
    }
    #[cfg(not(test))]
    match CURRENT.load(AtomicOrdering::Relaxed) {
        1 => UiLocale::Th,
        2 => UiLocale::De,
        _ => UiLocale::En,
    }
}

struct Formatters {
    number: DecimalFormatter,
    names: CollatorBorrowed<'static>,
}

impl Formatters {
    fn new(locale: UiLocale) -> Self {
        Self {
            number: decimal_formatter(locale, LOCALE_POLICY.group_digits),
            names: Collator::try_new(locale.tag().into(), Default::default())
                .expect("bundled UI collation data"),
        }
    }
}

fn decimal_formatter(locale: UiLocale, group_digits: bool) -> DecimalFormatter {
    let grouping = if group_digits {
        GroupingStrategy::Auto
    } else {
        GroupingStrategy::Never
    };
    DecimalFormatter::try_new(locale.tag().into(), grouping.into())
        .expect("bundled UI decimal data")
}

pub fn compare_names(left: &str, right: &str) -> Ordering {
    FORMATTERS.with(|f| f[current_locale() as usize].names.compare(left, right))
}

/// `s` in the current language (English when there is no translation).
pub fn tr(s: &'static str) -> &'static str {
    match current() {
        Lang::En => s,
        Lang::Th => ONBOARDING_TH
            .iter()
            .chain(TH)
            .find(|(en, _)| *en == s)
            .map_or(s, |(_, th)| th),
    }
}

/// [`tr`] for text that is not `'static` (labels built at run time).
pub fn tr_str(s: &str) -> String {
    match current() {
        Lang::En => s.to_string(),
        Lang::Th => ONBOARDING_TH
            .iter()
            .chain(TH)
            .find(|(en, _)| *en == s)
            .map_or_else(|| s.to_string(), |(_, th)| th.to_string()),
    }
}

/// Fill catalog placeholders with values in their original order.
pub fn tr_format(template: &'static str, values: &[&str]) -> String {
    formless_protocol::fill_display_template(tr(template), values)
}

pub fn activity_label(label: &str, answering: bool) -> String {
    if let Some(tool) = label.strip_prefix("running ") {
        tr_format("running {}", &[tool])
    } else if let Some(tool) = label.strip_prefix("step mode: waiting before ") {
        tr_format("step mode: waiting before {}", &[tool])
    } else if let Some(rest) = label.strip_prefix("pulling ") {
        if let Some((model, status)) = rest.split_once(": ") {
            tr_format("pulling {}: {}", &[model, status])
        } else {
            tr_str(label)
        }
    } else if let Some(rest) = label.strip_prefix("sub-agent step ") {
        if let Some((step, detail)) = rest.split_once(": ") {
            let detail = if answering && detail == "answering" {
                tr_str("answering")
            } else {
                detail.to_string()
            };
            tr_format("sub-agent step {}: {}", &[step, &detail])
        } else {
            tr_format("sub-agent step {}", &[rest])
        }
    } else {
        tr_str(label)
    }
}

/// Thai. Keep the English side exactly as the code writes it.
const ONBOARDING_TH: &[(&str, &str)] = &[
    // First-run and setup.
    ("OLLAMA_HOST is not a supported local address; add the provider manually.", "OLLAMA_HOST ไม่ใช่ที่อยู่ในเครื่องที่รองรับ โปรดเพิ่มผู้ให้บริการด้วยตนเอง"),
    ("OLLAMA_HOST points at a remote host; add it as a provider manually.", "OLLAMA_HOST ชี้ไปที่เครื่องอื่น โปรดเพิ่มผู้ให้บริการด้วยตนเอง"),
    ("No model API answered at the local OLLAMA_HOST address. Check Ollama or add the provider manually.", "API โมเดลที่ที่อยู่ OLLAMA_HOST ในเครื่องไม่ตอบสนอง ตรวจสอบ Ollama หรือเพิ่มผู้ให้บริการด้วยตนเอง"),
    ("Ollama's model API is available but has no models. Run `ollama pull MODEL`, then retry /setup, or choose another provider.", "เชื่อมต่อ Ollama API ได้ แต่ยังไม่มีโมเดล ใช้ `ollama pull MODEL` แล้วลอง /setup อีกครั้ง หรือเลือกผู้ให้บริการอื่น"),
    ("Local model API at {} has no models. Load a model in the local server, then retry /setup, or choose another provider.", "API โมเดลในเครื่องที่ {} ยังไม่มีโมเดล โหลดโมเดลบนเซิร์ฟเวอร์แล้วลอง /setup อีกครั้ง หรือเลือกผู้ให้บริการอื่น"),
    ("Local model API at {} offers {} model(s). Press Enter to select one, or choose another provider.", "API โมเดลในเครื่องที่ {} มี {} โมเดล กด Enter เพื่อเลือกโมเดล หรือเลือกผู้ให้บริการอื่น"),
    ("{} model", "{} โมเดล"),
    ("{} models", "{} โมเดล"),
    ("  (found: {})", "  (พบ {})"),
    ("  (${} found)", "  (พบ ${})"),
    ("Can't reach {} ({}). Start the server, then press Enter to retry (Esc for another provider).", "เชื่อมต่อ {} ไม่ได้ ({}) เริ่มเซิร์ฟเวอร์แล้วกด Enter เพื่อลองใหม่ (กด Esc เพื่อเลือกผู้ให้บริการอื่น)"),
    ("{} Enter it again. ({})", "{} ป้อนอีกครั้ง ({})"),
    ("Could not list models: {}{} Type a model name, then Enter. ({})", "ดึงรายการโมเดลไม่สำเร็จ: {}{} พิมพ์ชื่อโมเดลแล้วกด Enter ({})"),
    ("Probe failed: {}{} Press Enter to pick a model again. ({})", "ตรวจสอบไม่สำเร็จ: {}{} กด Enter เพื่อเลือกโมเดลอีกครั้ง ({})"),
    ("Welcome to Formless. Choose your model provider.", "ยินดีต้อนรับสู่ Formless เลือกผู้ให้บริการโมเดล"),
    ("Saved setup found. Enter a replacement API key, or press Enter to reuse its stored key when available (Esc to choose another provider).", "พบการตั้งค่าที่บันทึกไว้ ป้อนคีย์ API ใหม่ หรือกด Enter เพื่อใช้คีย์ที่บันทึกไว้ถ้ามี (กด Esc เพื่อเลือกผู้ให้บริการอื่น)"),
    ("Welcome back. Enter your provider base URL.", "ยินดีต้อนรับกลับมา ป้อน URL พื้นฐานของผู้ให้บริการ"),
    ("Enter your provider base URL (any OpenAI-compatible endpoint).", "ป้อน URL พื้นฐานของผู้ให้บริการ (ปลายทางใดก็ได้ที่รองรับ OpenAI API)"),
    ("Enter your API key (stored in the OS keychain).", "ป้อนคีย์ API ระบบจะเก็บคีย์ไว้ในพวงกุญแจของระบบปฏิบัติการ"),
    ("The API key contains whitespace inside it. Remove it before continuing.", "คีย์ API มีช่องว่างอยู่ภายใน โปรดลบช่องว่างก่อนดำเนินการต่อ"),
    ("Press Enter to use the highlighted provider.", "กด Enter เพื่อใช้ผู้ให้บริการที่ไฮไลต์อยู่"),
    ("Pick a model: type to filter, Up/Down, Enter.", "เลือกโมเดล: พิมพ์เพื่อกรอง ใช้ลูกศรขึ้นหรือลง แล้วกด Enter"),
    ("The endpoint listed no models; type a model name, then Enter.", "ปลายทางไม่แสดงรายการโมเดล ให้พิมพ์ชื่อโมเดลแล้วกด Enter"),
    ("This endpoint/model supports neither native nor prompt-based tool-calling. Press Enter to pick another model.", "ปลายทางหรือโมเดลนี้ไม่รองรับการเรียกเครื่องมือทั้งแบบโดยตรงและผ่านพรอมต์ กด Enter เพื่อเลือกโมเดลอื่น"),
    ("This endpoint uses no new key. Enter to confirm removing the previous endpoint's stored key, or Esc to go back. Nothing has been saved yet.", "ปลายทางนี้ไม่ใช้คีย์ใหม่ กด Enter เพื่อยืนยันการลบคีย์ที่บันทึกไว้ของปลายทางก่อนหน้า หรือกด Esc เพื่อย้อนกลับ ยังไม่ได้บันทึกอะไร"),
    ("Choose your model provider.", "เลือกผู้ให้บริการโมเดล"),
    ("Pick a model.", "เลือกโมเดล"),
    ("Pick reasoning effort.", "เลือกระดับการใช้เหตุผล"),
    ("Probing endpoint (connectivity + streaming + tool-calling)…", "กำลังตรวจสอบปลายทาง (การเชื่อมต่อ การสตรีม และการเรียกเครื่องมือ)…"),
    ("Setup cancelled; your existing setup is unchanged.", "ยกเลิกการตั้งค่าแล้ว การตั้งค่าเดิมยังอยู่"),
    ("New here? /tour runs a 2-minute guided first task (/tour skip hides this for good).", "เพิ่งเริ่มใช้ใช่ไหม ใช้ /tour เพื่อทดลองงานแรกแบบมีคำแนะนำใน 2 นาที (ใช้ /tour skip เพื่อซ่อนคำแนะนำนี้)"),
    ("tour skipped; /tour starts it any time", "ข้ามการแนะนำแล้ว ใช้ /tour เพื่อเริ่มได้ทุกเมื่อ"),
    ("Use /tour to start, /tour skip to hide the offer, and /tour cleanup to archive the tour and retire its sample.", "ใช้ /tour เพื่อเริ่ม /tour skip เพื่อซ่อนคำแนะนำ และ /tour cleanup เพื่อเก็บเซสชันและเลิกใช้เครื่องมือตัวอย่าง"),
    ("Build a Tool named {} that counts the words, lines and characters of a text. Reuse it if it already exists. Then call it on: \"The quick brown fox jumps over the lazy dog.\"", "สร้างเครื่องมือชื่อ {} เพื่อนับจำนวนคำ บรรทัด และอักขระในข้อความ หากมีอยู่แล้วให้ใช้เครื่องมือเดิม แล้วเรียกใช้กับข้อความนี้: \"The quick brown fox jumps over the lazy dog.\""),
    ("Use the existing Tool {} to count the words, lines and characters of: \"The quick brown fox jumps over the lazy dog.\"", "ใช้เครื่องมือ {} ที่มีอยู่เพื่อนับจำนวนคำ บรรทัด และอักขระในข้อความนี้: \"The quick brown fox jumps over the lazy dog.\""),
    ("Tour 1/3 · Press Enter to run the sample task in this Session. /tour cleanup archives the tour and retires its sample.", "แนะนำ 1/3 · กด Enter เพื่อทำงานตัวอย่างในเซสชันนี้ ใช้ /tour cleanup เพื่อเก็บเซสชันและเลิกใช้เครื่องมือตัวอย่าง"),
    ("Tour 2/3 · The agent built the sample Tool. Open the Tools view with Tab to inspect its code and versions.", "แนะนำ 2/3 · เอเจนต์สร้างเครื่องมือตัวอย่างแล้ว กด Tab เพื่อเปิดมุมมองเครื่องมือและดูโค้ดกับเวอร์ชัน"),
    ("Tour 2/3 · The agent reused the sample Tool. Open the Tools view with Tab to inspect its code and versions.", "แนะนำ 2/3 · เอเจนต์ใช้เครื่องมือตัวอย่างเดิม กด Tab เพื่อเปิดมุมมองเครื่องมือและดูโค้ดกับเวอร์ชัน"),
    ("Tour 3/3 · Done. The agent used its sample Tool. /help lists commands and keys.", "แนะนำ 3/3 · เสร็จแล้ว เอเจนต์ใช้เครื่องมือตัวอย่างแล้ว ดูคำสั่งและปุ่มลัดด้วย /help"),
    ("Tour guidance paused. Return to the Guided tour Session or type /tour to continue.", "หยุดคำแนะนำชั่วคราว กลับไปที่เซสชัน Guided tour หรือพิมพ์ /tour เพื่อดำเนินการต่อ"),
    ("Tour guidance stopped. Use /tour to start a new sample task.", "หยุดคำแนะนำแล้ว ใช้ /tour เพื่อเริ่มงานตัวอย่างใหม่"),
    ("The tour send was unconfirmed. Check the Guided tour Session before retrying.", "ยังไม่ได้รับการยืนยันการส่งงานตัวอย่าง ตรวจสอบเซสชัน Guided tour ก่อนลองใหม่"),
    ("The tour send did not start a new Run. Use /tour to try again.", "การส่งงานตัวอย่างไม่ได้เริ่มการรันใหม่ ใช้ /tour เพื่อลองอีกครั้ง"),
    ("The tour built its Tool but did not use it successfully. Check the transcript for details.", "สร้างเครื่องมือตัวอย่างแล้วแต่ใช้งานไม่สำเร็จ ดูรายละเอียดในประวัติการสนทนา"),
    ("The agent answered without building or using the sample Tool. Some models answer directly. Try /tour with a different model.", "เอเจนต์ตอบโดยไม่ได้สร้างหรือใช้เครื่องมือตัวอย่าง บางโมเดลตอบโดยตรง ลองใช้ /tour กับโมเดลอื่น"),
    ("The tour Run paused. Check the Run error in this Session, or use /tour to try again.", "การรันงานตัวอย่างหยุดชั่วคราว ตรวจสอบข้อผิดพลาดในเซสชันนี้ หรือใช้ /tour เพื่อลองอีกครั้ง"),
    ("The tour Run was interrupted. Use /tour to try again.", "การรันงานตัวอย่างถูกขัดจังหวะ ใช้ /tour เพื่อลองอีกครั้ง"),
    ("The tour Run ended with status {}. Check the transcript for details.", "การรันงานตัวอย่างสิ้นสุดด้วยสถานะ {} ดูรายละเอียดในประวัติการสนทนา"),
    ("Tour Sessions archived: {}.", "เก็บเซสชันแนะนำแล้ว {} เซสชัน"),
    ("The sample Tool was retired.", "เลิกใช้เครื่องมือตัวอย่างแล้ว"),
    ("The sample Tool was kept because it was modified or pinned.", "เก็บเครื่องมือตัวอย่างไว้เนื่องจากมีการแก้ไขหรือปักหมุด"),
    ("⚠ The endpoint didn't stream its test reply: answers may arrive all at once, and a long one can look stuck until it ends.", "⚠ ปลายทางไม่ได้สตรีมคำตอบทดสอบ คำตอบอาจปรากฏพร้อมกันทั้งหมด และคำตอบยาวอาจดูเหมือนค้างจนกว่าจะเสร็จ"),
    ("Approvals are on: a Tool asks before it uses files, the network or programs.", "เปิดการอนุมัติแล้ว เครื่องมือจะขออนุญาตก่อนใช้ไฟล์ เครือข่าย หรือโปรแกรม"),
    ("Tools run without asking (approvals are off). To be asked first, set security.secure = true in config.toml or start with `formless --secure`.", "เครื่องมือทำงานโดยไม่ถาม (ปิดการอนุมัติ) หากต้องการให้ถามก่อน ให้ตั้ง security.secure = true ใน config.toml หรือเริ่มด้วย `formless --secure`"),
    ("Provider", "ผู้ให้บริการ"),
    ("API key", "คีย์ API"),
    ("Model", "โมเดล"),
    ("Reasoning effort", "ระดับการใช้เหตุผล"),
    ("Tool-calling check", "ตรวจสอบการเรียกเครื่องมือ"),
    ("Base URL", "URL พื้นฐาน"),
    ("Custom URL…", "URL กำหนดเอง…"),
    ("          Ctrl+R hide · paste works", "          Ctrl+R ซ่อน · วางคีย์ได้"),
    ("          Ctrl+R show · paste works", "          Ctrl+R แสดง · วางคีย์ได้"),
    ("default (provider)", "ค่าเริ่มต้น (ผู้ให้บริการ)"),
    ("Enter continue · Esc back (at Provider: cancel) · Ctrl+C quit", "Enter ดำเนินการต่อ · Esc ย้อนกลับ (ที่หน้าผู้ให้บริการ: ยกเลิก) · Ctrl+C ออก"),
    ("Enter continue · Esc back · Ctrl+C quit", "Enter ดำเนินการต่อ · Esc ย้อนกลับ · Ctrl+C ออก"),
    ("More: formless profiles list", "ดูเพิ่มเติมด้วย formless profiles list"),
    ("First approval? Tools run in a sandbox with no access at all; each capability above", "อนุมัติครั้งแรกใช่ไหม เครื่องมือทำงานแยกและไม่มีสิทธิ์เข้าถึงอะไรโดยค่าเริ่มต้น"),
    ("(files, network, programs…) is something this Tool asks to use. y lets it keep using", "รายการด้านบนคือสิทธิ์ที่เครื่องมือนี้ขอ เช่น ไฟล์ เครือข่าย หรือโปรแกรม กด y เพื่ออนุญาตต่อเนื่อง"),
    ("them, o allows just this call, s for this Session, n says no. Change your mind any", "กด o เพื่ออนุญาตครั้งเดียว กด s สำหรับเซสชันนี้ หรือกด n เพื่อปฏิเสธ คุณเปลี่ยนใจได้ทุกเมื่อ"),
    ("time: /approvals lists what you allowed, /revoke takes it back.", "ใช้ /approvals เพื่อดูสิทธิ์ที่อนุญาต และ /revoke เพื่อถอนอนุญาต"),
    (" always    ", " อนุญาตเสมอ    "),
    (" once    ", " ครั้งเดียว    "),
    (" this Session    ", " เซสชันนี้    "),
    (" deny  ", " ปฏิเสธ  "),
    ("This profile needs setup. {}", "โปรไฟล์นี้ต้องตั้งค่า {}"),
    ("Welcome back: you were setting up {}. {}", "ยินดีต้อนรับกลับมา คุณกำลังตั้งค่า {} อยู่ {}"),
    (" Get one at {}", " รับคีย์ได้ที่ {}"),
    ("Found ${}: press Enter to use it, or type a different key.", "พบ ${} กด Enter เพื่อใช้คีย์นี้ หรือป้อนคีย์อื่น"),
    ("Fetching models from {}…", "กำลังดึงรายการโมเดลจาก {}…"),
    ("Found {}. {}", "พบ {} {}"),
    ("   step {} of 5 · {}", "   ขั้นที่ {} จาก 5 · {}"),
    (" ◇ Formless setup · profile: {} ", " ◇ ตั้งค่า Formless · โปรไฟล์: {} "),
    ("Cancelled pending request. {}", "ยกเลิกคำขอที่รออยู่แล้ว {}"),
    ("Saving config failed: {}", "บันทึกการตั้งค่าไม่สำเร็จ: {}"),
];

/// Thai UI copy outside onboarding.
const TH: &[(&str, &str)] = &[
    // Status bar and activity.
    ("ready", "พร้อม"),
    ("running", "กำลังทำงาน"),
    ("no session", "ไม่มีเซสชัน"),
    ("waiting for model", "รอโมเดล"),
    ("thinking", "กำลังคิด"),
    ("responding", "กำลังตอบ"),
    ("working", "กำลังทำงาน"),
    ("provider stalled", "ผู้ให้บริการไม่ตอบสนอง"),
    ("awaiting your approval", "รอการอนุมัติจากคุณ"),
    ("awaiting your answer", "รอคำตอบจากคุณ"),
    ("answering", "กำลังตอบ"),
    ("rate limited", "ถูกจำกัดอัตราการเรียกใช้"),
    (
        "download progress unavailable for {}; /models checks installed models",
        "ไม่มีข้อมูลความคืบหน้าการดาวน์โหลด {}; ใช้ /models เพื่อตรวจสอบโมเดลที่ติดตั้ง",
    ),
    ("Esc to stop", "Esc เพื่อหยุด"),
    (
        "{} · retrying in {}s {} · {}",
        "{} · ลองใหม่ใน {} วินาที {} · {}",
    ),
    ("{} · retrying… {} · {}", "{} · ลองใหม่… {} · {}"),
    ("{} · failed model {}", "{} · โมเดลที่ล้มเหลว {}"),
    ("{} {}… ({})", "{} {}… ({})"),
    ("{}m ago", "{} นาทีที่แล้ว"),
    ("{}h ago", "{} ชม.ที่แล้ว"),
    ("{}d ago", "{} วันที่แล้ว"),
    ("just now", "เมื่อกี้"),
    ("running {}", "กำลังทำงาน {}"),
    ("pulling {}: {}", "กำลังดึง {}: {}"),
    ("step mode: waiting before {}", "โหมดทีละขั้น: รอก่อนเรียก {}"),
    ("sub-agent step {}", "ตัวแทนย่อย ขั้นที่ {}"),
    ("sub-agent step {}: {}", "ตัวแทนย่อย ขั้นที่ {}: {}"),
    ("reconnecting to the daemon…", "กำลังเชื่อมต่อเดมอนใหม่…"),
    // Command groups (the palette and /help).
    ("Session", "เซสชัน"),
    ("Run control", "ควบคุมการทำงาน"),
    ("Tools", "เครื่องมือ"),
    ("Integrations", "การเชื่อมต่อ"),
    ("Settings", "การตั้งค่า"),
    ("App", "แอป"),
    ("Keys", "ปุ่มลัด"),
    // Common command descriptions.
    (
        "start a new Session, optionally from a template",
        "เริ่มเซสชันใหม่ (เลือกจากเทมเพลตได้)",
    ),
    (
        "list and switch Sessions (T toggles lineage tree)",
        "ดูและสลับเซสชัน (กด T เพื่อสลับมุมมองต้นไม้)",
    ),
    ("fork the current Session", "แยกเซสชันปัจจุบัน"),
    ("search all Sessions", "ค้นหาทุกเซสชัน"),
    (
        "edit your last message and retry from there",
        "แก้ข้อความล่าสุดแล้วลองใหม่จากตรงนั้น",
    ),
    ("stop the current Run (Esc)", "หยุดการทำงานปัจจุบัน (Esc)"),
    (
        "continue an interrupted or paused Run",
        "ทำงานต่อจากที่ถูกขัดจังหวะหรือหยุดไว้",
    ),
    (
        "drop an interrupted or paused Run",
        "ทิ้งงานที่ถูกขัดจังหวะหรือหยุดไว้",
    ),
    (
        "re-run your last message, optionally on another model; the old answer stays in a fork",
        "ส่งข้อความล่าสุดอีกครั้ง (เลือกโมเดลอื่นได้) คำตอบเดิมเก็บไว้ในเซสชันที่แยกออกมา",
    ),
    (
        "cap the current (or next) Run at N steps; it pauses there",
        "จำกัดจำนวนขั้นของงานนี้ (หรืองานถัดไป) ที่ N แล้วหยุดรอ",
    ),
    (
        "rate the last answer 👍 (feeds Run metrics and routing)",
        "ให้คะแนนคำตอบล่าสุด 👍",
    ),
    (
        "rate the last answer 👎 (feeds Run metrics and routing)",
        "ให้คะแนนคำตอบล่าสุด 👎",
    ),
    (
        "the files the last Run changed, with diffs",
        "ไฟล์ที่งานล่าสุดแก้ไข พร้อมส่วนที่เปลี่ยน",
    ),
    (
        "put the last Run's file changes back (one file, or all)",
        "ย้อนการแก้ไขไฟล์ของงานล่าสุด (ไฟล์เดียวหรือทั้งหมด)",
    ),
    (
        "TUI: recheck a pending Step before choosing an action",
        "TUI: ตรวจสอบขั้นตอนที่ค้างอยู่อีกครั้งก่อนเลือกการดำเนินการ",
    ),
    (
        "step mode: pause before top-level Tool calls only (Enter run, e edit, s skip)",
        "โหมดทีละขั้น: หยุดก่อนเรียกเครื่องมือระดับบนสุดเท่านั้น (Enter ทำ, e แก้, s ข้าม)",
    ),
    (
        "the same prompt on two models; each can run tools in the shared working directory",
        "ส่งคำถามเดียวกันให้สองโมเดล แต่ละโมเดลสามารถเรียกใช้เครื่องมือในไดเรกทอรีทำงานที่ใช้ร่วมกันได้",
    ),
    (
        "the messages queued for after this Run: edit, remove or reorder them",
        "ข้อความที่รอส่งหลังงานนี้: แก้ ลบ หรือจัดลำดับ",
    ),
    (
        "expand or fold the last long Run's \"What I did\"",
        "เปิดหรือพับสรุป \"สิ่งที่ทำ\" ของงานล่าสุด",
    ),
    (
        "pick the model and effort (fuzzy search)",
        "เลือกโมเดลและระดับการคิด",
    ),
    (
        "the daemon: memory, CPU, database, running work",
        "เดมอน: หน่วยความจำ CPU ฐานข้อมูล งานที่กำลังทำ",
    ),
    (
        "disk used by Sessions, artifacts, logs, backups",
        "พื้นที่ดิสก์ที่เซสชัน ไฟล์ผลลัพธ์ บันทึก และสำรองข้อมูลใช้",
    ),
    (
        "what clean-up would free; `run` frees it",
        "ดูว่าการล้างข้อมูลจะคืนพื้นที่เท่าไร; `run` เพื่อล้างจริง",
    ),
    ("back up the database now", "สำรองฐานข้อมูลตอนนี้"),
    (
        "all commands and keys (also ? on an empty input)",
        "คำสั่งและปุ่มลัดทั้งหมด (หรือกด ? ตอนช่องพิมพ์ว่าง)",
    ),
    (
        "quit the TUI (the daemon keeps running)",
        "ออกจาก TUI (เดมอนยังทำงานต่อ)",
    ),
    // Banners and blocks.
    ("Plan", "แผน"),
    ("Plan done", "แผนเสร็จแล้ว"),
    ("Queued for after this Run", "รอส่งหลังงานนี้"),
    ("What I did", "สิ่งที่ทำ"),
    ("Step mode · about to call", "โหมดทีละขั้น · กำลังจะเรียก"),
    (
        "Enter run it · e edit the arguments · s skip it · a run the rest · Esc stop the Run",
        "Enter ทำ · e แก้อาร์กิวเมนต์ · s ข้าม · a ทำที่เหลือทั้งหมด · Esc หยุดงาน",
    ),
    ("The last Run was", "งานล่าสุด"),
    ("profile", "โปรไฟล์"),
    (
        "Enter (empty input) or /resume retries it · /abandon closes it",
        "Enter (ช่องว่าง) หรือ /resume เพื่อลองใหม่ · /abandon เพื่อปิด",
    ),
];

/// Thai short weekdays, Sunday first.
const TH_DAYS: [&str; 7] = ["อา.", "จ.", "อ.", "พ.", "พฤ.", "ศ.", "ส."];
/// Thai short months.
const TH_MONTHS: [&str; 12] = [
    "ม.ค.",
    "ก.พ.",
    "มี.ค.",
    "เม.ย.",
    "พ.ค.",
    "มิ.ย.",
    "ก.ค.",
    "ส.ค.",
    "ก.ย.",
    "ต.ค.",
    "พ.ย.",
    "ธ.ค.",
];

/// A message time in the current language: `now`/`2m`/`3h`, a weekday
/// and time, or a day, month and time.
pub fn stamp(kind: Stamp, at: chrono::DateTime<chrono::Local>) -> String {
    use chrono::{Datelike, Timelike};
    match (current(), kind) {
        (Lang::En, Stamp::Now) => "now".into(),
        (Lang::En, Stamp::Minutes(m)) => format!("{m}m"),
        (Lang::En, Stamp::Hours(h)) => format!("{h}h"),
        (Lang::En, Stamp::Weekday) => at.format("%a %H:%M").to_string(),
        (Lang::En, Stamp::Date) => at.format("%-d %b %H:%M").to_string(),
        (Lang::Th, Stamp::Now) => "เมื่อกี้".into(),
        (Lang::Th, Stamp::Minutes(m)) => format!("{m} นาที"),
        (Lang::Th, Stamp::Hours(h)) => format!("{h} ชม."),
        (Lang::Th, Stamp::Weekday) => format!(
            "{} {:02}:{:02}",
            TH_DAYS[at.weekday().num_days_from_sunday() as usize],
            at.hour(),
            at.minute()
        ),
        (Lang::Th, Stamp::Date) => format!(
            "{} {} {:02}:{:02}",
            at.day(),
            TH_MONTHS[at.month0() as usize],
            at.hour(),
            at.minute()
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stamp {
    Now,
    Minutes(i64),
    Hours(i64),
    Weekday,
    Date,
}

/// A whole number with the locale's digit grouping.
pub fn number(n: impl Into<Decimal>) -> String {
    FORMATTERS.with(|f| {
        f[current_locale() as usize]
            .number
            .format_to_string(&n.into())
    })
}

#[derive(Clone, Copy)]
pub enum Money {
    Usage,
    Estimate,
    Report,
}

#[derive(serde::Deserialize)]
struct MoneyPolicy {
    usage: [i16; 2],
    estimate: [i16; 2],
    report: [i16; 2],
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalePolicy {
    group_digits: bool,
    money: MoneyPolicy,
}

static LOCALE_POLICY: LazyLock<LocalePolicy> = LazyLock::new(|| {
    let json = include_str!("../../../relay/web/locale-policy.js")
        .trim()
        .strip_prefix("globalThis.formlessLocale = ")
        .and_then(|source| source.strip_suffix(';'))
        .expect("shared locale policy script");
    serde_json::from_str(json).expect("shared locale policy")
});

pub fn money(value: f64, context: Money) -> String {
    let [min, max] = match context {
        Money::Usage => LOCALE_POLICY.money.usage,
        Money::Estimate => LOCALE_POLICY.money.estimate,
        Money::Report => LOCALE_POLICY.money.report,
    };
    let Ok(mut amount) = Decimal::try_from_f64(value.abs(), FloatPrecision::RoundTrip) else {
        return "—".into();
    };
    // Intl.NumberFormat rounds decimal ties away from zero, unlike
    // Decimal::round's half-even default. Apply the sign after rounding.
    amount
        .absolute
        .round_with_mode(-max, fixed_decimal::UnsignedRoundingMode::HalfExpand);
    amount.absolute.trim_end();
    amount.absolute.pad_end(-min);
    let locale = current_locale();
    let magnitude = FORMATTERS.with(|f| f[locale as usize].number.format_to_string(&amount));
    let sign = if value.is_sign_negative() { "-" } else { "" };
    match locale {
        UiLocale::En => format!("{sign}${magnitude}"),
        UiLocale::Th => format!("{sign}US${magnitude}"),
        UiLocale::De => format!("{sign}{magnitude}\u{a0}$"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn thai_is_used_when_chosen_and_english_fills_gaps() {
        let at = chrono::Local
            .with_ymd_and_hms(2026, 3, 3, 14, 2, 0)
            .unwrap();
        with_lang(Lang::Th, || {
            assert_eq!(tr("ready"), "พร้อม");
            assert_eq!(tr_str("thinking"), "กำลังคิด");
            assert_eq!(tr("not in the catalog"), "not in the catalog");
            assert_eq!(stamp(Stamp::Date, at), "3 มี.ค. 14:02");
            assert_eq!(stamp(Stamp::Weekday, at), "อ. 14:02");
            assert_eq!(stamp(Stamp::Minutes(5), at), "5 นาที");
        });
        with_lang(Lang::En, || {
            assert_eq!(tr("ready"), "ready");
            assert_eq!(stamp(Stamp::Date, at), "3 Mar 14:02");
        });
        assert_eq!(resolve_locale("th").language(), Lang::Th);
        assert_eq!(resolve_locale("en").language(), Lang::En);
        assert_eq!(resolve_locale("th-TH").language(), Lang::Th);
        assert_eq!(resolve_locale(" th-TH ").language(), Lang::Th);
        assert_eq!(resolve_locale("th_TH.UTF-8").language(), Lang::Th);
        assert_eq!(resolve_locale("en-US").language(), Lang::En);
        assert_eq!(resolve_locale("en_US.UTF-8").language(), Lang::En);
        assert_eq!(number(1234567), "1,234,567");
        assert_eq!(number(-12), "-12");
        // Every Thai row translates a distinct English string.
        let mut keys: Vec<&str> = TH.iter().map(|(en, _)| *en).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), TH.len());
    }

    #[test]
    fn positional_templates_translate_relative_times_and_activity_labels() {
        with_lang(Lang::Th, || {
            assert_eq!(tr_format("{}m ago", &["45"]), "45 นาทีที่แล้ว");
            assert_eq!(activity_label("running build", false), "กำลังทำงาน build");
            assert_eq!(
                activity_label("pulling ollama: downloading 42%", false),
                "กำลังดึง ollama: downloading 42%"
            );
            assert_eq!(
                tr_format(
                    "download progress unavailable for {}; /models checks installed models",
                    &["ollama"]
                ),
                "ไม่มีข้อมูลความคืบหน้าการดาวน์โหลด ollama; ใช้ /models เพื่อตรวจสอบโมเดลที่ติดตั้ง"
            );
            assert_eq!(
                activity_label("sub-agent step 2: answering", true),
                "ตัวแทนย่อย ขั้นที่ 2: กำลังตอบ"
            );
            assert_eq!(
                activity_label("sub-agent step 2: run_tool", false),
                "ตัวแทนย่อย ขั้นที่ 2: run_tool"
            );
            assert_eq!(
                activity_label("sub-agent step 2: answering", false),
                "ตัวแทนย่อย ขั้นที่ 2: answering"
            );
            assert_eq!(
                activity_label("step mode: waiting before shell", false),
                "โหมดทีละขั้น: รอก่อนเรียก shell"
            );
            assert_eq!(
                tr_format(
                    "{} · retrying in {}s {} · {}",
                    &["ถูกจำกัดอัตราการเรียกใช้", "8", "(2/5)", "Esc เพื่อหยุด"]
                ),
                "ถูกจำกัดอัตราการเรียกใช้ · ลองใหม่ใน 8 วินาที (2/5) · Esc เพื่อหยุด"
            );
            assert_eq!(
                tr_format("{} {}… ({})", &["●", "กำลังคิด", "12s"]),
                "● กำลังคิด… (12s)"
            );
        });
    }

    #[test]
    fn locale_selection_keeps_catalog_and_auto_formats_separate() {
        assert_eq!(
            select_locale("auto", || "de_DE.UTF-8".into()).language(),
            Lang::En
        );
        assert_eq!(
            select_locale("auto", || "th_TH.UTF-8".into()).language(),
            Lang::Th
        );
        assert_eq!(
            select_locale("auto", || "C.UTF-8".into()).language(),
            Lang::En
        );
        assert_eq!(select_locale("en", || unreachable!()).language(), Lang::En);
    }

    #[test]
    fn decimal_formatter_can_disable_grouping() {
        let tokens = 1234567.into();
        let grouped = decimal_formatter(UiLocale::De, true);
        let ungrouped = decimal_formatter(UiLocale::De, false);
        assert_eq!(grouped.format_to_string(&tokens), "1.234.567");
        assert_eq!(ungrouped.format_to_string(&tokens), "1234567");
    }

    #[test]
    fn shared_locale_fixture_formats_whole_tokens_and_usd() {
        let fixture = locale_fixture();
        for (tag, entry) in fixture["locales"].as_object().unwrap() {
            with_system_locale(tag, || {
                let tokens = fixture["tokens"].as_i64().unwrap();
                assert_eq!(number(tokens), entry["number"].as_str().unwrap(), "{tag}");
                assert_eq!(
                    fixture["amounts"].as_array().unwrap().len(),
                    entry["money"].as_array().unwrap().len(),
                    "{tag}"
                );
                for (example, expected) in fixture["amounts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(entry["money"].as_array().unwrap())
                {
                    let context = match example[0].as_str().unwrap() {
                        "usage" => Money::Usage,
                        "estimate" => Money::Estimate,
                        "report" => Money::Report,
                        other => panic!("unknown money context: {other}"),
                    };
                    assert_eq!(
                        money(example[1].as_f64().unwrap(), context),
                        expected.as_str().unwrap(),
                        "{tag}"
                    );
                }
                assert_eq!(money(f64::INFINITY, Money::Usage), "—");
            });
        }
    }
}

#[cfg(test)]
pub(crate) fn locale_fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../relay/locale-fixture.json")).unwrap()
}

#[cfg(test)]
pub(crate) fn with_system_locale<T>(system: &str, f: impl FnOnce() -> T) -> T {
    with_locale(select_locale("auto", || system.to_owned()), f)
}

#[cfg(test)]
#[test]
fn onboarding_copy_has_thai_entries_and_uses_catalog_calls() {
    let tui = concat!(include_str!("lib.rs"), include_str!("tour.rs"));
    let core = include_str!("../../formless-core/src/local_servers.rs");
    let missing: Vec<_> = ONBOARDING_TH
        .iter()
        .filter_map(|(english, thai)| {
            let literal = serde_json::to_string(english).unwrap();
            let direct = tui.match_indices(&literal).any(|(offset, _)| {
                let prefix = tui[..offset].trim_end();
                prefix.ends_with("tr(") || prefix.ends_with("tr_format(")
            });
            let through_offer = core.contains(&literal) && tui.contains("offer_with(tr_format)");
            let discovery_template = english
                .replace("OLLAMA_HOST", "{env}")
                .replace("Ollama", "{app}");
            let discovery_hint = english.contains("OLLAMA_HOST")
                && core.contains(&serde_json::to_string(&discovery_template).unwrap())
                && tui.contains("discovery.hint.as_deref().map(i18n::tr_str)");
            (!(direct || through_offer || discovery_hint)
                || english.matches("{}").count() != thai.matches("{}").count()
                || !thai.chars().any(|c| ('\u{e00}'..='\u{e7f}').contains(&c)))
            .then_some(*english)
        })
        .collect();
    assert!(
        missing.is_empty(),
        "Untranslated onboarding text {missing:?}"
    );
}
