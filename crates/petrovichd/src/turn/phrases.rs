//! Нормализация распознанной речи и локальные текстовые фильтры:
//! удаление слова активации, стоп/повтор/прощание, отсев междометий и артефактов STT.

/// Единая нормализация фразы: нижний регистр, «ё → е», без пунктуации и лишних пробелов.
pub(super) fn dedup_key(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'ё' => 'е',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Расстояние Левенштейна для коротких слов: нужно только сравнить
/// распознанное имя с «петрович».
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Хвост-приглашение в конце ответа: «Что дальше, Макс?», «Чем помочь?».
/// Фраза не несёт смысла, поэтому выкидываем её целиком.
pub(super) fn is_filler_tail(text: &str) -> bool {
    let phrase = text
        .split_once(',')
        .filter(|(_, suffix)| {
            let name = suffix.trim().trim_end_matches(['?', '!', '.']);
            name.starts_with(char::is_uppercase) && name.chars().all(char::is_alphabetic)
        })
        .map_or(text, |(phrase, _)| phrase);
    let key = dedup_key(phrase);
    const TAILS: &[&str] = &[
        "что дальше",
        "чем помочь",
        "чем еще помочь",
        "что еще",
        "куда дальше",
        "продолжим",
        "есть еще вопросы",
        "обращайтесь",
    ];
    TAILS.contains(&key.as_str())
}

/// Убирает обращение «Петрович» в начале распознанной фразы. STT часто
/// добавляет перед именем «эй» или «слушай» — их тоже убираем, но только
/// если следом действительно идёт имя.
pub fn strip_wake_word(text: &str) -> String {
    let t = text.trim();
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let clean = |w: &str| {
        w.trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
    };
    let is_wake = |w: &str| {
        let c = clean(w);
        if matches!(c.as_str(), "петрович" | "petrovich") {
            return true;
        }
        // STT перевирает имя: «Петмович», «Петровитч». Две правки — ещё имя;
        // «петровна» отсекается по окончанию.
        let n = c.chars().count();
        (6..=10).contains(&n)
            && c.starts_with("пет")
            && (c.ends_with("ич") || c.ends_with("тч"))
            && edit_distance(&c, "петрович") <= 2
    };
    let mut found = None;
    for (i, w) in words.iter().take(3).enumerate() {
        if is_wake(w) {
            found = Some(i);
            break;
        }
        let filler = clean(w);
        if !matches!(filler.as_str(), "эй" | "слушай" | "окей" | "hey" | "okay") {
            break;
        }
    }
    match found {
        Some(i) => words[i + 1..].join(" "),
        None => t.to_owned(),
    }
}

/// Короткие команды остановки обрабатываются без LLM, чтобы реакция была
/// мгновенной и не зависела от сети.
pub(super) fn is_stop_phrase(text: &str) -> bool {
    matches!(
        dedup_key(text).as_str(),
        "стоп"
            | "пауза"
            | "на паузу"
            | "хватит"
            | "замолчи"
            | "замолчи пожалуйста"
            | "отмена"
            | "отмени"
            | "отбой"
            | "остановись"
            | "перестань"
            | "отстань"
            | "тихо"
            | "заткнись"
            | "stop"
            | "pause"
            | "quiet"
    )
}

/// Локальные команды повтора: реакция мгновенная и не тратит токены.
pub(super) fn is_repeat_phrase(text: &str) -> bool {
    matches!(
        dedup_key(text).as_str(),
        "повтори"
            | "повтори пожалуйста"
            | "повтори последнее"
            | "скажи еще раз"
            | "еще раз"
            | "что ты сказал"
            | "что ты сказала"
            | "repeat"
    )
}

/// Фразы естественного завершения разговора: пользователь благодарит,
/// соглашается или прощается и больше не ждёт ответа.
pub fn is_farewell_phrase(text: &str) -> bool {
    matches!(
        dedup_key(text).as_str(),
        "спасибо"
            | "спасибо большое"
            | "спасибо тебе"
            | "спасибо петрович"
            | "благодарю"
            | "ок"
            | "окей"
            | "понял"
            | "поняла"
            | "понятно"
            | "ясно"
            | "хорошо"
            | "ладно"
            | "все"
            | "на этом все"
            | "все спасибо"
            | "больше ничего"
            | "ничего"
            | "ничего не надо"
            | "не надо"
            | "пока"
            | "до свидания"
            | "спокойной ночи"
            | "доброй ночи"
            | "свободен"
            | "отбой"
            | "отдыхай"
            | "молодец"
            | "отлично"
            | "супер"
            | "класс"
            | "круто"
            | "thanks"
            | "thank you"
            | "bye"
            | "goodbye"
            | "never mind"
            | "that is all"
            | "thats all"
    )
}

/// Реплика состоит только из междометий и коротких откликов: так звучит
/// обрывок чужого разговора, а не просьба.
pub(super) fn is_interjection_only(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    !words.is_empty()
        && words.len() <= 3
        && words.iter().all(|w| {
            matches!(
                w.as_str(),
                "а" | "ага"
                    | "угу"
                    | "ну"
                    | "да"
                    | "нет"
                    | "не"
                    | "ой"
                    | "ах"
                    | "ох"
                    | "эх"
                    | "э"
                    | "эм"
                    | "м"
                    | "мм"
                    | "хм"
                    | "о"
                    | "так"
                    | "вот"
                    | "ладно"
                    | "ок"
                    | "окей"
                    | "ok"
                    | "okay"
            )
        })
}

/// Известные галлюцинации Whisper на тишине и шуме.
pub(super) fn is_stt_artifact(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
        return true;
    }
    let t = trimmed.to_lowercase();
    [
        "продолжение следует",
        "редактор субтитров",
        "автор субтитров",
        "корректор",
        "субтитры создавал",
        "субтитры сделал",
        "субтитры подготовил",
        "переводчик",
        "озвучено",
        "dima torzok",
        "dimatorzok",
        "спасибо за просмотр",
        "спасибо за внимание",
        "подписывайтесь на канал",
        "подпишись на канал",
        "ставьте лайки",
        "благодарю за внимание",
        "thank you for watching",
        "thanks for watching",
        "please subscribe",
        "amara.org",
        "[музыка]",
        "(музыка)",
    ]
    .iter()
    .any(|p| t.contains(p))
}
