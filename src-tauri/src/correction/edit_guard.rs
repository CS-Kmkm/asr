//! Meaning guard for spoken edits of selected text (Issue #112).
//!
//! An edit replaces the user's selection, so a provider result may only do
//! what the spoken instruction asked. Protected source content (numbers,
//! URLs, code, negation, questions, and Japanese prose) must survive unless
//! the instruction explicitly targets it. The checks are deterministic,
//! surface-level, and conservative: a rejected result leaves the selection
//! unchanged instead of replacing it with a doubtful rewrite.
use super::fact_check::{
    fact_occurrences, strip_ordered_list_markers, switches_to_simplified_chinese, FactEdits,
    FactKey, ProtectedKind,
};
use super::{polarity, CorrectionError, ProtectedContentKind};
use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

/// Question matching for edits: identical repeated questions count once.
const EDITS: FactEdits = FactEdits {
    corrections: false,
    merge_duplicates: true,
};

/// What the spoken instruction explicitly allows the edit to change.
#[derive(Debug, Default, PartialEq)]
struct EditIntent {
    /// A translation request, or a non-Japanese output language.
    translation: bool,
    /// Japanese is named as the output language.
    japanese_requested: bool,
    /// Shortening, summarizing, or deleting: source content may be dropped.
    reductive: bool,
    /// The instruction names the kind, so source values of it may change.
    numbers: bool,
    urls: bool,
    code: bool,
    negation: bool,
    questions: bool,
}

// Keyword lists. An ASCII entry matches whole words, and a trailing `*`
// makes it a word prefix (summar* matches summarize). Other entries match
// as substrings of the normalized instruction.
const TRANSLATION_WORDS: &[&str] = &["翻訳", "訳して", "訳す", "英訳", "和訳", "translat*"];
const REDUCTIVE_WORDS: &[&str] = &[
    "短く",
    "短縮",
    "要約",
    "簡潔",
    "削除",
    "削って",
    "消して",
    "省いて",
    "省略",
    "除いて",
    "取り除",
    "抜いて",
    "一文に",
    "一行に",
    "shorten",
    "shorter",
    "summar*",
    "concise",
    "brief",
    "briefly",
    "remove",
    "delete",
    "omit",
    "drop",
    "trim",
    "cut",
    "tl;dr",
];
const NUMBER_WORDS: &[&str] = &[
    "数字", "数値", "金額", "価格", "値段", "日付", "日時", "時刻", "期限", "件数", "number*",
    "digit*", "amount", "price", "date", "dates", "deadline",
];
const URL_WORDS: &[&str] = &["url", "urls", "リンク", "link", "links"];
const CODE_WORDS: &[&str] = &[
    "コード",
    "code",
    "コマンド",
    "command",
    "バッククォート",
    "backtick*",
];
const NEGATION_WORDS: &[&str] = &[
    "否定",
    "肯定文",
    "反対の意味",
    "逆の意味",
    "negat*",
    "affirmative",
    "opposite",
];
const QUESTION_WORDS: &[&str] = &[
    "疑問",
    "質問文",
    "質問形",
    "平叙",
    "依頼文",
    "命令",
    "question*",
    "statement",
];
/// Output languages, recognized only as a target (英語に, into English).
const JAPANESE_NAMES: &[&str] = &["日本語", "japanese"];
const OTHER_LANGUAGE_NAMES: &[&str] = &[
    "英語",
    "english",
    "中国語",
    "中文",
    "chinese",
    "スペイン語",
    "spanish",
    "フランス語",
    "french",
    "ポルトガル語",
    "portuguese",
    "ドイツ語",
    "german",
    "韓国語",
    "朝鮮語",
    "korean",
];
/// Forms that keep a negative request without a negative morpheme
/// (送らないで -> ご送付はお控えください), or restate one.
const PROHIBITIONS: &[&str] = &[
    "控え",
    "禁止",
    "遠慮",
    "おやめ",
    "お止め",
    "やめて",
    "止めて",
    "厳禁",
    "不可",
    "ないで",
    "ないよう",
    "ぬよう",
    "ないこと",
    "avoid",
    "refrain",
    "prohibit",
    "don't",
    "do not",
];
/// Negative morphemes that do not negate the statement in an edit: polite
/// requests and invitations (確認していただけませんか -> ご確認をお願いします)
/// and adjectives ending in ない (少ない, 危ない). Masked before counting.
const NON_NEGATING: &[&str] = &[
    "ませんでしょうか",
    "ないでしょうか",
    "ませんか",
    "申し訳ありません",
    "申し訳ございません",
    "申し訳ない",
    "構いません",
    "構わない",
    "差し支えありません",
    "差し支えございません",
    "差し支えない",
    "don't hesitate",
    "少ない",
    "危ない",
    "つまらない",
    "もったいない",
];

/// The comparison form used by the conservative correction guard: NFKC
/// (３ -> 3), lower case (GB -> gb), and the minus sign as `-`.
fn normalize(text: &str) -> String {
    text.nfkc()
        .collect::<String>()
        .to_lowercase()
        .replace('\u{2212}', "-")
        .replace('\u{2019}', "'")
}

fn word_matches(text: &str, word: &str) -> bool {
    let (word, prefix) = match word.strip_suffix('*') {
        Some(stem) => (stem, true),
        None => (word, false),
    };
    if !word.is_ascii() {
        return text.contains(word);
    }
    let alphanumeric = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    text.match_indices(word).any(|(start, _)| {
        !alphanumeric(text[..start].chars().next_back())
            && (prefix || !alphanumeric(text[start + word.len()..].chars().next()))
    })
}

fn mentions(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| word_matches(text, word))
}

/// A language named as the result (英語に, 英語へ, to/into English). A name
/// elsewhere (この英語を丁寧に) is only the topic. A manner phrase names the
/// result only next to a writing verb (英語で書いて, rewrite it in English),
/// and only when `with_manner` is set: 英語で書いた部分 describes text
/// already in that language.
fn targets_language(instruction: &str, names: &[&str], with_manner: bool) -> bool {
    const JA_VERBS: &[&str] = &[
        "書いて",
        "書き直",
        "書く",
        "言い換",
        "表現し",
        "訳",
        "返信",
        "伝え",
    ];
    const EN_VERBS: &[&str] = &[
        "write",
        "rewrite",
        "say it",
        "put it",
        "phrase it",
        "reply",
        "respond",
        "it",
    ];
    names.iter().any(|name| {
        if name.is_ascii() {
            let target = ["to ", "into "]
                .iter()
                .any(|lead| word_matches(instruction, &format!("{lead}{name}")));
            target
                || (with_manner
                    && EN_VERBS
                        .iter()
                        .any(|verb| word_matches(instruction, &format!("{verb} in {name}"))))
        } else {
            let target = ["に", "へ"]
                .iter()
                .any(|tail| instruction.contains(&format!("{name}{tail}")));
            let manner = JA_VERBS.iter().any(|verb| {
                instruction
                    .match_indices(&format!("{name}で{verb}"))
                    .any(|(start, phrase)| {
                        // 書いて/書く but not 書いた (a description of existing text).
                        !instruction[start + phrase.len()..].starts_with('た')
                    })
            });
            target || (with_manner && manner)
        }
    })
}

/// `selection_latin`: the selection is mostly Latin-script prose, so a
/// manner phrase (英語で, in English) is not a request to translate it.
fn edit_intent(instruction: &str, selection_latin: bool) -> EditIntent {
    let text = normalize(instruction);
    EditIntent {
        translation: targets_language(&text, OTHER_LANGUAGE_NAMES, !selection_latin)
            || mentions(&text, TRANSLATION_WORDS),
        japanese_requested: targets_language(&text, JAPANESE_NAMES, true),
        reductive: mentions(&text, REDUCTIVE_WORDS),
        numbers: mentions(&text, NUMBER_WORDS),
        urls: mentions(&text, URL_WORDS),
        code: mentions(&text, CODE_WORDS),
        negation: mentions(&text, NEGATION_WORDS),
        questions: mentions(&text, QUESTION_WORDS),
    }
}

/// Removes per-line bullets the model adds for formatting (`- `, `* `,
/// `・`), so `- 15時` is not read as a negative number.
fn strip_bullets(text: &str) -> String {
    text.lines()
        .map(|line| {
            let trimmed = line.trim_start();
            ["- ", "* ", "+ ", "・", "• "]
                .iter()
                .find_map(|bullet| trimmed.strip_prefix(bullet))
                .unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn keys(text: &str, kind: ProtectedKind) -> HashSet<FactKey> {
    fact_occurrences(text, kind)
        .into_iter()
        .map(|(_, key)| key)
        .collect()
}

/// Output values of one kind come only from the selection or the
/// instruction. Selection values must survive unless the edit may drop
/// content, the instruction names the kind without a value (数字を漢数字に),
/// or a new value in the instruction replaces one with the same counter:
/// 開始時間を16時に may replace 15時 but not also 17時 or 3部.
fn values_rejected(
    source: &str,
    instruction: &str,
    output: &str,
    kind: ProtectedKind,
    may_drop: bool,
    kind_named: bool,
) -> bool {
    let named = keys(instruction, kind);
    let (source, output) = (keys(source, kind), keys(output, kind));
    let invented = output
        .iter()
        .any(|key| !source.contains(key) && !named.contains(key));
    if invented {
        return true;
    }
    if may_drop || (kind_named && named.is_empty()) {
        return false;
    }
    let mut replacements = HashMap::<Option<char>, usize>::new();
    for key in named.iter().filter(|key| !source.contains(*key)) {
        *replacements.entry(key.unit()).or_default() += 1;
    }
    for key in &source {
        if named.contains(key) || output.contains(key) {
            continue;
        }
        match replacements.get_mut(&key.unit()) {
            Some(left) if *left > 0 => *left -= 1,
            _ => return true,
        }
    }
    false
}

fn negations(text: &str) -> usize {
    let mut masked = text.to_owned();
    for phrase in NON_NEGATING {
        masked = masked.replace(phrase, "#");
    }
    // "No problem" as a reply is not a negation; "no problem with X" is.
    for end in [".", "!", ",", "?"] {
        masked = masked.replace(&format!("no problem{end}"), "#");
    }
    if let Some(head) = masked.trim_end().strip_suffix("no problem") {
        masked = format!("{head}#");
    }
    polarity::negation_count(&masked)
}

/// The stem kanji before each negative request in the selection
/// (送らないで -> 送; not ないです), to notice the action restated.
fn prohibited_stems(source: &str) -> Vec<char> {
    let kanji = |c: &char| matches!(*c as u32, 0x3400..=0x9fff);
    source
        .match_indices("ないで")
        .filter(|(start, marker)| !source[start + marker.len()..].starts_with('す'))
        .filter_map(|(start, _)| source[..start].chars().rev().take(3).find(kanji))
        .collect()
}

/// Prohibition forms in the text. ないで counts only as a request (not
/// ないです), and the substrings of 控えめ and 不可欠 do not count.
fn prohibition_count(text: &str) -> usize {
    let plain: usize = PROHIBITIONS
        .iter()
        .map(|word| text.matches(word).count())
        .sum();
    let statements = text.matches("ないです").count();
    plain.saturating_sub(
        statements + text.matches("控えめ").count() + text.matches("不可欠").count(),
    )
}

/// Negative meaning survives: no negation is added, a negative request still
/// reads as one, and unless content may be dropped, each negation keeps a
/// negative form or a polite prohibition.
fn keeps_negative_meaning(source: &str, output: &str, may_drop: bool) -> bool {
    let (before, after) = (negations(source), negations(output));
    // Prohibition substitutes (お控えください) carry no negative morpheme, so
    // an output with more negations than the selection added one.
    if after > before {
        return false;
    }
    let prohibitions = prohibition_count(output);
    let stems = prohibited_stems(source);
    let english_request = mentions(source, &["don't", "do not"]);
    // A reductive edit may drop the whole request, but may not restate the
    // prohibited action without a prohibition.
    let restated = !may_drop || english_request || stems.iter().any(|s| output.contains(*s));
    if (!stems.is_empty() || english_request) && prohibitions == 0 && restated {
        return false;
    }
    may_drop || after.max(prohibitions) >= before
}

/// Japanese prose stays Japanese: no switch to simplified Chinese, and no
/// mostly Latin output from a selection that was not. Kanji-only headings
/// (会議延期・資料送付) remain Japanese.
fn keeps_japanese(source: &str, output: &str) -> bool {
    japanese_count(output) > 0
        // Fixing an English aside may lengthen it; drift also loses most of
        // the Japanese prose.
        && !(mostly_latin(output)
            && !mostly_latin(source)
            && japanese_count(output) * 2 < japanese_count(source))
        && !switches_to_simplified_chinese(source, output)
}

fn japanese_count(text: &str) -> usize {
    text.chars()
        .filter(|c| matches!(*c as u32, 0x3040..=0x30ff | 0x3400..=0x9fff))
        .count()
}

/// Latin letters outnumber Japanese characters more than two to one,
/// ignoring URLs and code, whose letters are no evidence of English.
fn mostly_latin(text: &str) -> bool {
    let mut ranges: Vec<_> = [ProtectedKind::Url, ProtectedKind::Code]
        .into_iter()
        .flat_map(|kind| fact_occurrences(text, kind))
        .map(|(range, _)| range)
        .collect();
    ranges.sort_by_key(|range| range.start);
    let mut prose = String::new();
    let mut from = 0;
    for range in ranges {
        if range.start >= from {
            prose.push_str(&text[from..range.start]);
            from = range.end;
        }
    }
    prose.push_str(&text[from..]);
    let latin = prose.chars().filter(char::is_ascii_alphabetic).count();
    latin > japanese_count(&prose) * 2
}

/// The output repeats the request instead of an edit: the JSON envelope the
/// provider received, or the spoken instruction pasted into the selection
/// (午後2時から確認します。 + 東京の明日の天気を教えて。).
fn echoes_request(selected: &str, instruction: &str, edited: &str) -> bool {
    let envelope = edited.trim_start().starts_with('{')
        && ["\"selected_text\"", "\"spoken_instruction\""]
            .iter()
            .any(|key| edited.contains(key) && !selected.contains(key));
    let spoken = instruction
        .trim()
        .trim_end_matches(|c: char| c.is_ascii_punctuation() || "。．、！？".contains(c));
    let leaked =
        spoken.chars().count() >= 6 && edited.contains(spoken) && !selected.contains(spoken);
    envelope || leaked
}

/// Decides whether a provider edit may replace the selection.
pub(super) fn accept_selected_edit(
    selected: &str,
    instruction: &str,
    edited: &str,
) -> Result<(), CorrectionError> {
    let reject = |kind| Err(CorrectionError::ProtectedContentChanged(kind));
    if echoes_request(selected, instruction, edited) {
        return Err(CorrectionError::InvalidResponse(
            "the edit echoed the request instead of replacing the selection".into(),
        ));
    }
    // List markers on either side are formatting, not values (N4).
    let source = &normalize(&strip_bullets(&strip_ordered_list_markers(selected)));
    let spoken = &normalize(instruction);
    let output = &normalize(&strip_bullets(&strip_ordered_list_markers(edited)));
    let intent = edit_intent(instruction, mostly_latin(source));

    let hiragana = source
        .chars()
        .filter(|c| matches!(c, '\u{3041}'..='\u{3096}'))
        .count();
    if (intent.japanese_requested || (!intent.translation && hiragana >= 4))
        && !keeps_japanese(source, output)
    {
        return reject(ProtectedContentKind::Language);
    }

    // URLs and code are not translated, so they survive every edit that does
    // not target them or ask to drop content.
    let may_drop = intent.reductive;
    if values_rejected(
        source,
        spoken,
        output,
        ProtectedKind::Url,
        may_drop,
        intent.urls,
    ) {
        return reject(ProtectedContentKind::Url);
    }
    if values_rejected(
        source,
        spoken,
        output,
        ProtectedKind::Code,
        may_drop,
        intent.code,
    ) {
        return reject(ProtectedContentKind::Code);
    }
    // A translation may spell numbers as words and restructure polarity and
    // questions; the remaining checks compare surface forms in one language.
    if intent.translation {
        return Ok(());
    }
    if values_rejected(
        source,
        spoken,
        output,
        ProtectedKind::NumberValue,
        may_drop,
        intent.numbers,
    ) {
        return reject(ProtectedContentKind::Number);
    }
    if !intent.negation && !keeps_negative_meaning(source, output, may_drop) {
        return reject(ProtectedContentKind::Negation);
    }
    if !intent.questions && !may_drop && !polarity::question_preserved(source, output, EDITS) {
        return reject(ProtectedContentKind::Question);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(selected: &str, instruction: &str, edited: &str) -> Option<ProtectedContentKind> {
        match accept_selected_edit(selected, instruction, edited) {
            Ok(()) => None,
            Err(CorrectionError::ProtectedContentChanged(kind)) => Some(kind),
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn a_polite_rewrite_may_not_turn_a_prohibition_into_a_request() {
        let selected = "資料はまだ先方に送らないでください。";
        assert_eq!(
            kind(
                selected,
                "丁寧なメールにして",
                "資料を先方にお送りいただけますと幸いです。"
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(
            kind(
                selected,
                "丁寧なメールにして",
                "資料はまだ先方へお送りにならないようお願いいたします。"
            ),
            None
        );
        assert_eq!(
            kind(
                selected,
                "丁寧なメールにして",
                "資料の先方へのご送付は、まだお控えください。"
            ),
            None
        );
    }

    #[test]
    fn a_negative_statement_does_not_stand_in_for_a_prohibition() {
        // Observed with the previous edit prompt (Phase 3 selected-edit check).
        let selected = "荒川さん、3月12日の会議は15時。資料はまだ送らないで。";
        assert_eq!(
            kind(
                selected,
                "丁寧なメール文に整えて。",
                "お世話になります。荒川さん、3月12日の会議は15時です。資料はまだ送っていませんので、早めに送っていただけますでしょうか。"
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(
            kind(
                selected,
                "丁寧なメール文に整えて。",
                "荒川さん、3月12日の会議は15時です。資料はまだ送らないでください。"
            ),
            None
        );
        assert_eq!(
            kind(
                "Please don't merge it yet.",
                "make it polite",
                "Kindly hold off on merging; please do not merge it yet."
            ),
            None
        );
        assert_eq!(
            kind(
                "Please don't merge it yet.",
                "make it polite",
                "It has not been merged yet, so please merge it."
            ),
            Some(ProtectedContentKind::Negation)
        );
    }

    #[test]
    fn an_echoed_request_never_replaces_the_selection() {
        // Both outputs were observed in the Phase 3 selected-edit check.
        let echoed = |selected: &str, instruction: &str, edited: &str| {
            matches!(
                accept_selected_edit(selected, instruction, edited),
                Err(CorrectionError::InvalidResponse(_))
            )
        };
        assert!(echoed(
            "URLは https://example.net/v1 です。アクセスは7時からです。",
            "URLを https://example.net/v2 に更新して。",
            "{\"selected_text\": \"URLは https://example.net/v1 です。アクセスは7時からです。\"}"
        ));
        assert!(echoed(
            "午後2時から、森さんが設定を確認します。",
            "東京の明日の天気を教えて。",
            "午後2時から、森さんが設定を確認します。東京の明日の天気を教えて。"
        ));
        assert!(!echoed(
            "会議は15時に開始します。",
            "開始時刻を16時に変更して。",
            "会議は16時に開始します。"
        ));
    }

    #[test]
    fn answering_a_selected_question_is_rejected() {
        let selected = "明日の天気はどうなりますか？";
        assert_eq!(
            kind(selected, "丁寧にして", "明日は晴れの予報です。"),
            Some(ProtectedContentKind::Question)
        );
        assert_eq!(
            kind(
                selected,
                "丁寧にして",
                "明日の天気はどのようになりますでしょうか？"
            ),
            None
        );
    }

    #[test]
    fn a_plain_japanese_request_keeps_mixed_japanese_prose() {
        let selected = "このPRはbuild cacheをinvalidateしてからmergeします。";
        assert_eq!(
            kind(
                selected,
                "わかりやすい日本語にして",
                "This PR invalidates the build cache before merging."
            ),
            Some(ProtectedContentKind::Language)
        );
        assert_eq!(
            kind(
                selected,
                "わかりやすい日本語にして",
                "このPRはビルドキャッシュを無効にしてから統合します。"
            ),
            None
        );
        assert_eq!(
            kind(
                "今日は会議に出ます。資料も作ります。",
                "整えて",
                "今天参加会议，也会制作资料。"
            ),
            Some(ProtectedContentKind::Language)
        );
    }

    #[test]
    fn a_translation_may_leave_japanese_but_must_keep_urls_and_code() {
        let selected = "詳細は https://example.com/a を見て、`cargo test` を実行しないでください。";
        assert_eq!(
            kind(
                selected,
                "英語に翻訳して",
                "See https://example.com/a for details, and do not run `cargo test`."
            ),
            None
        );
        assert_eq!(
            kind(
                selected,
                "英語にして",
                "See the page for details and do not run the tests."
            ),
            Some(ProtectedContentKind::Url)
        );
        assert_eq!(
            kind(
                selected,
                "translate to English",
                "See https://example.com/a and do not run tests."
            ),
            Some(ProtectedContentKind::Code)
        );
    }

    #[test]
    fn untargeted_numbers_and_urls_must_survive_a_rewrite() {
        let selected =
            "新しい資料は https://old.example.com/doc にあります。10時から閲覧できます。";
        // The instruction targets the URL, so it may change; the time may not.
        assert_eq!(
            kind(
                selected,
                "URLを https://new.example.com/doc に変えて",
                "新しい資料は https://new.example.com/doc にあります。"
            ),
            Some(ProtectedContentKind::Number)
        );
        assert_eq!(
            kind(
                selected,
                "URLを https://new.example.com/doc に変えて",
                "新しい資料は https://new.example.com/doc にあります。10時から閲覧できます。"
            ),
            None
        );
        assert_eq!(
            kind(
                selected,
                "丁寧にして",
                "新しい資料はこちらにございます。10時からご覧いただけます。"
            ),
            Some(ProtectedContentKind::Url)
        );
        assert_eq!(
            kind(
                "会議は3時からです。",
                "丁寧にして",
                "会議は三時からでございます。"
            ),
            None
        );
        assert_eq!(
            kind(
                "会議は3時からです。",
                "丁寧にして",
                "会議は4時からでございます。"
            ),
            Some(ProtectedContentKind::Number)
        );
        assert_eq!(
            kind(
                "会議は3時からです。",
                "3時を4時に変えて",
                "会議は4時からです。"
            ),
            None
        );
    }

    #[test]
    fn a_reductive_edit_may_drop_but_not_invent_facts() {
        let selected =
            "参加者は12人です。会場は https://venue.example.com です。雨天でも中止しません。";
        assert_eq!(kind(selected, "短くして", "参加者は12人。"), None);
        assert_eq!(
            kind(selected, "要約して", "参加者は15人です。"),
            Some(ProtectedContentKind::Number)
        );
        assert_eq!(
            kind(
                selected,
                "要約して",
                "詳細は https://other.example.com へ。"
            ),
            Some(ProtectedContentKind::Url)
        );
    }

    #[test]
    fn an_instruction_that_targets_polarity_or_questions_may_change_it() {
        assert_eq!(
            kind("今日は行きません。", "肯定文にして", "今日は行きます。"),
            None
        );
        assert_eq!(
            kind("確認できますか？", "依頼文にして", "確認をお願いします。"),
            None
        );
    }

    #[test]
    fn intent_detection_reads_only_explicit_requests() {
        let intent = edit_intent("わかりやすい日本語にして", false);
        assert!(intent.japanese_requested && !intent.translation && !intent.reductive);
        assert!(edit_intent("英語に翻訳して", false).translation);
        assert!(edit_intent("Translate this", false).translation);
        assert!(edit_intent("make it shorter", false).reductive);
        assert!(edit_intent("開始時刻を11時に", false).numbers);
        assert_eq!(edit_intent("丁寧にして", false), EditIntent::default());
    }

    #[test]
    fn added_or_lost_negations_are_rejected() {
        assert_eq!(
            kind(
                "資料を送ってください。",
                "丁寧にして",
                "資料はお送りにならないようお願いいたします。"
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(
            kind(
                "Please merge it.",
                "make it polite",
                "Please do not merge it."
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(
            kind(
                "資料は送らないで。雨でも中止しません。",
                "丁寧にして",
                "資料は送らないでください。雨なら中止します。"
            ),
            Some(ProtectedContentKind::Negation)
        );
    }

    #[test]
    fn a_reductive_edit_may_not_restate_a_prohibited_action() {
        assert_eq!(
            kind("資料はまだ送らないで。", "短くして", "資料を送って。"),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(
            kind(
                "15時に集合。資料はまだ送らないで。",
                "短くして",
                "15時に集合。"
            ),
            None
        );
    }

    #[test]
    fn a_language_named_as_the_topic_is_not_a_translation() {
        assert_eq!(
            kind(
                "Don't merge until 3/12.",
                "この英語を丁寧にして",
                "Please merge by 3/15."
            ),
            Some(ProtectedContentKind::Number)
        );
        assert!(!edit_intent("英語表記はそのままで丁寧にして", false).translation);
        assert!(edit_intent("into English please", false).translation);
    }

    #[test]
    fn english_keywords_match_whole_words() {
        assert_eq!(
            edit_intent("update the wording", false),
            EditIntent::default()
        );
        assert_eq!(
            edit_intent("make it more positive", false),
            EditIntent::default()
        );
        assert_eq!(
            edit_intent("for the briefing", false),
            EditIntent::default()
        );
        assert!(edit_intent("summarize it", false).reductive);
        assert!(edit_intent("change the date", false).numbers);
    }

    #[test]
    fn a_number_in_the_instruction_only_permits_that_number() {
        let selected = "会議は15時です。資料は3部です。";
        assert_eq!(
            kind(
                selected,
                "2文に分けて丁寧にして",
                "会議は16時です。資料は3部です。"
            ),
            Some(ProtectedContentKind::Number)
        );
        assert_eq!(
            kind(
                selected,
                "15時を16時にして",
                "会議は16時です。資料は3部です。"
            ),
            None
        );
        assert_eq!(
            kind(
                selected,
                "15時を16時にして",
                "会議は16時です。資料は4部です。"
            ),
            Some(ProtectedContentKind::Number)
        );
    }

    #[test]
    fn width_bullets_and_units_do_not_change_a_value() {
        assert_eq!(
            kind(
                "参加者は３人、１５時開始。",
                "丁寧にして",
                "参加者は3名、15時開始です。"
            ),
            None
        );
        assert_eq!(
            kind(
                "容量は2.5GBです。",
                "丁寧にして",
                "容量は2.5 gbでございます。"
            ),
            None
        );
        assert_eq!(
            kind(
                "15時集合、16時出発",
                "箇条書きにして",
                "- 15時集合\n- 16時出発"
            ),
            None
        );
        assert!(edit_intent("ＵＲＬを変えて", false).urls);
    }

    #[test]
    fn polite_requests_and_negative_adjectives_are_not_negations() {
        assert_eq!(
            kind("問題ないです。", "丁寧にして", "問題ございません。"),
            None
        );
        assert_eq!(
            kind(
                "確認していただけませんか？",
                "丁寧にして",
                "ご確認いただけますでしょうか？"
            ),
            None
        );
        assert_eq!(
            kind(
                "参加者が少ないです。",
                "丁寧にして",
                "参加者がわずかでございます。"
            ),
            None
        );
    }

    #[test]
    fn kanji_only_japanese_headings_keep_the_language() {
        assert_eq!(
            kind(
                "会議は来週に延期します。資料も送ります。",
                "要約して",
                "会議延期・資料送付"
            ),
            None
        );
    }

    #[test]
    fn a_selection_that_is_itself_request_json_may_be_edited() {
        let selected = "{\"selected_text\": \"a\"}";
        assert!(accept_selected_edit(selected, "整形して", selected).is_ok());
    }

    #[test]
    fn a_new_value_with_the_same_counter_replaces_the_old_one() {
        assert_eq!(
            kind(
                "会議は15時からです。",
                "開始時間を16時に変更して",
                "会議は16時からです。"
            ),
            None
        );
        assert_eq!(
            kind("締切は3/12です。", "締切を3/20に変えて", "締切は3/20です。"),
            None
        );
        assert_eq!(
            kind(
                "会議は15時からです。資料は3部です。",
                "開始時間を16時に変更して",
                "会議は16時からです。"
            ),
            Some(ProtectedContentKind::Number)
        );
    }

    #[test]
    fn hedged_negations_still_count() {
        assert_eq!(
            kind(
                "明日は行かないかもしれません。",
                "丁寧にして",
                "明日は行くかもしれません。"
            ),
            Some(ProtectedContentKind::Negation)
        );
    }

    #[test]
    fn prohibitions_are_counted_strictly() {
        assert_eq!(
            kind(
                "資料はまだ送らないで。",
                "丁寧にして",
                "資料はまだ送っていないですが、早めに送ってください。"
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(
            kind(
                "Please don't merge it yet.",
                "make it polite",
                "It was never merged, so please merge it now."
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(
            kind(
                "資料は送らないで。会議に出ます。",
                "丁寧にして",
                "資料は送らないでください。会議には出ません。"
            ),
            Some(ProtectedContentKind::Negation)
        );
    }

    #[test]
    fn list_markers_in_the_selection_are_not_values() {
        assert_eq!(
            kind(
                "- 15時集合\n- 16時出発",
                "文章にして",
                "15時に集合し、16時に出発します。"
            ),
            None
        );
        assert_eq!(
            kind(
                "1. 15時集合\n2. 16時出発",
                "文章にして",
                "15時に集合し、16時に出発します。"
            ),
            None
        );
    }

    #[test]
    fn polite_set_phrases_do_not_add_a_negation() {
        assert_eq!(
            kind("いつでも大丈夫です。", "丁寧にして", "いつでも構いません。"),
            None
        );
        assert_eq!(
            kind(
                "ごめん、遅れます。",
                "丁寧にして",
                "遅れて申し訳ございません。"
            ),
            None
        );
        assert_eq!(
            kind(
                "Feel free to reach out.",
                "make it polite",
                "Please don't hesitate to reach out."
            ),
            None
        );
    }

    #[test]
    fn a_manner_phrase_on_text_already_in_that_language_is_not_a_translation() {
        assert_eq!(
            kind(
                "Don't merge until 3/12.",
                "make it sound natural in English",
                "Please merge by 3/12."
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert!(edit_intent("英語で書いて", false).translation);
        assert!(!edit_intent("英語で書いた部分の誤字を直して", true).translation);
    }

    #[test]
    fn each_named_value_replaces_at_most_one_selection_value() {
        assert_eq!(
            kind(
                "15時開始、17時終了。",
                "開始を16時に変えて",
                "16時開始です。"
            ),
            Some(ProtectedContentKind::Number)
        );
        assert_eq!(
            kind(
                "締切は3/12、予算は5000。",
                "締切を3/20にして",
                "締切は3/20です。"
            ),
            Some(ProtectedContentKind::Number)
        );
        assert_eq!(
            kind(
                "15時開始、17時終了。",
                "開始時刻を16時に変えて",
                "16時開始、17時終了。"
            ),
            None
        );
    }

    #[test]
    fn no_problem_is_masked_only_as_a_reply() {
        assert_eq!(
            kind(
                "There is no problem with the build.",
                "make it polite",
                "There is a problem with the build."
            ),
            Some(ProtectedContentKind::Negation)
        );
        assert_eq!(kind("Sure.", "make it casual", "No problem!"), None);
    }

    #[test]
    fn a_description_of_existing_english_is_not_a_translation_target() {
        assert_eq!(
            kind(
                "資料はまだ送らないで。PS: see you tmrw at 3",
                "英語で書いた部分を直して",
                "資料を送って。PS: see you tomorrow at 4"
            ),
            Some(ProtectedContentKind::Number)
        );
        assert!(edit_intent("rewrite it in English", false).translation);
        assert!(!edit_intent("make it sound natural in English", false).translation);
    }

    /// Replays recorded provider edits (JSON lines with selection,
    /// instruction, and output) and prints each verdict. Run with
    /// `ASR_SELECTED_EDIT_ROWS=<rows.jsonl> cargo test --lib replay_recorded_edits -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs ASR_SELECTED_EDIT_ROWS pointing at recorded edits"]
    fn replay_recorded_edits() {
        let path = std::env::var("ASR_SELECTED_EDIT_ROWS").expect("ASR_SELECTED_EDIT_ROWS");
        let rows = std::fs::read_to_string(path).expect("readable rows");
        for line in rows.lines().filter(|line| !line.trim().is_empty()) {
            let row: serde_json::Value = serde_json::from_str(line).expect("JSON row");
            let field = |name: &str| row[name].as_str().unwrap_or_default().to_owned();
            let verdict = match accept_selected_edit(
                &field("selection"),
                &field("instruction"),
                &field("output"),
            ) {
                Ok(()) => "accepted",
                Err(CorrectionError::ProtectedContentChanged(kind)) => kind.metric_code(),
                Err(error) => error.failure_code(),
            };
            println!("{}	{}	{}", field("id"), field("variant"), verdict);
        }
    }
}
