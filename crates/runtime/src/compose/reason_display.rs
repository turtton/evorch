//! The text of a refusal that names a profile and a model, bounded in length without losing
//! its reason.
//!
//! A profile or model name has no length limit, so a label cut by position can leave nothing of
//! the reason. Here the reason is kept whole and the labels give way.

use std::fmt::Write;

use super::scrub_secret;

const ELLIPSIS: char = '…';
/// What each label keeps at least when the text does not fit.
const LABEL_FLOOR: usize = 5;

/// `labels` (`(name, value)` pairs) and `reason` as `name=value name=value: reason`, with the
/// secret removed first and the whole bounded to `limit` characters. Within the limit it is the
/// text `format!` gives. Over it the reason is kept (cut only when it alone, with the fixed
/// parts and the floor of each label, exceeds the limit) and the labels are shortened with `…`
/// from their ends, each keeping at least five characters.
pub(super) fn bounded_detail(
    labels: &[(&str, &str)],
    reason: &str,
    secret: &str,
    limit: usize,
) -> String {
    let values: Vec<String> = labels
        .iter()
        .map(|(_, value)| scrub_secret(value, secret))
        .collect();
    let reason = scrub_secret(reason, secret);
    let render = |values: &[String], reason: &str| {
        let mut text = String::new();
        for (index, ((name, _), value)) in labels.iter().zip(values).enumerate() {
            if index > 0 {
                text.push(' ');
            }
            let _ = write!(text, "{name}={value}");
        }
        let _ = write!(text, ": {reason}");
        text
    };
    let whole = render(&values, &reason);
    if whole.chars().count() <= limit {
        return whole;
    }
    let fixed: usize = labels
        .iter()
        .map(|(name, _)| name.chars().count() + 1)
        .sum::<usize>()
        + labels.len().saturating_sub(1)
        + 2;
    let floor: usize = values
        .iter()
        .map(|value| value.chars().count().min(LABEL_FLOOR))
        .sum();
    let reason_room = limit.saturating_sub(fixed + floor);
    let reason: String = reason.chars().take(reason_room.max(1)).collect();
    let room = limit
        .saturating_sub(fixed + reason.chars().count())
        .max(floor);
    // Each label may keep an equal share; a short one leaves its spare to the longer ones.
    let mut shares = vec![0_usize; values.len()];
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by_key(|index| values[*index].chars().count());
    let mut left = room;
    for (done, index) in order.iter().enumerate() {
        let share = left / (values.len() - done);
        shares[*index] = values[*index].chars().count().min(share.max(LABEL_FLOOR));
        left = left.saturating_sub(shares[*index]);
    }
    let shortened: Vec<String> = values
        .iter()
        .zip(&shares)
        .map(|(value, share)| {
            if value.chars().count() <= *share {
                value.clone()
            } else {
                value
                    .chars()
                    .take(share.saturating_sub(1))
                    .chain([ELLIPSIS])
                    .collect()
            }
        })
        .collect();
    let text = render(&shortened, &reason);
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REASON: &str =
        "unsupported: effort \"high\" is not supported by m. To continue, change the effort.";

    fn labels<'a>(profile: &'a str, model: &'a str) -> [(&'a str, &'a str); 2] {
        [("profile", profile), ("model", model)]
    }

    // Given: a text that fits
    // When: it is bounded
    // Then: it is exactly what `format!` gives
    #[test]
    fn a_text_that_fits_is_unchanged() {
        let text = bounded_detail(&labels("claude", "sonnet"), REASON, "", 500);
        assert_eq!(text, format!("profile=claude model=sonnet: {REASON}"));
    }

    // Given: names far longer than the limit, with multi-byte characters and the API key
    // When: they are bounded to 500 and to 465
    // Then: the whole reason survives, the result is within the limit, shortened labels end
    //       in `…`, and the key never appears
    #[test]
    fn long_labels_give_way_and_the_reason_stays_whole() {
        let profile = format!("プロファイル{}sk-secret", "あ".repeat(600));
        let model = "モ".repeat(300);
        for limit in [500, 465] {
            let text = bounded_detail(&labels(&profile, &model), REASON, "sk-secret", limit);
            assert!(
                text.chars().count() <= limit,
                "{} > {limit}",
                text.chars().count()
            );
            assert!(text.ends_with(&format!(": {REASON}")), "{text}");
            assert!(text.contains('…') && !text.contains("sk-secret"), "{text}");
            assert!(text.starts_with("profile=プロファイル"), "{text}");
        }
    }

    // Given: a reason that is itself too long
    // When: it is bounded
    // Then: only the reason is cut, to what the limit leaves after the labels' floor
    #[test]
    fn only_an_oversized_reason_is_cut() {
        let reason = "r".repeat(600);
        let text = bounded_detail(&labels("p", "m"), &reason, "", 100);
        assert_eq!(text.chars().count(), 100);
        assert!(text.starts_with("profile=p model=m: rrr"), "{text}");
    }
}
