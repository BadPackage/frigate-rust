use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

static PYTHON_GROUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\(?:g<(\w+)>|(\d+))").expect("valid pattern"));

/// Jaro-Winkler similarity in `[0.0, 1.0]`.
pub fn jaro_winkler_similarity(s1: &str, s2: &str, prefix_weight: f64) -> f64 {
    if s1 == s2 {
        return 1.0;
    }
    let a: Vec<char> = s1.chars().collect();
    let b: Vec<char> = s2.chars().collect();
    let len1 = a.len();
    let len2 = b.len();
    if len1 == 0 || len2 == 0 {
        return 0.0;
    }

    let match_dist = (len1.max(len2) / 2).saturating_sub(1);
    let mut a_matched = vec![false; len1];
    let mut b_matched = vec![false; len2];
    let mut matches = 0usize;

    for i in 0..len1 {
        let start = i.saturating_sub(match_dist);
        let end = (i + match_dist + 1).min(len2);
        for j in start..end {
            if !b_matched[j] && a[i] == b[j] {
                a_matched[i] = true;
                b_matched[j] = true;
                matches += 1;
                break;
            }
        }
    }

    if matches == 0 {
        return 0.0;
    }

    let mut transpositions = 0usize;
    let mut k = 0usize;
    for i in 0..len1 {
        if !a_matched[i] {
            continue;
        }
        while !b_matched[k] {
            k += 1;
        }
        if a[i] != b[k] {
            transpositions += 1;
        }
        k += 1;
    }

    let m = matches as f64;
    let jaro = (m / len1 as f64 + m / len2 as f64 + (m - (transpositions / 2) as f64) / m) / 3.0;
    if jaro < 0.7 {
        return jaro;
    }

    let prefix_len = a
        .iter()
        .zip(b.iter())
        .take(4)
        .take_while(|(ca, cb)| ca == cb)
        .count();

    jaro + (prefix_len as f64) * prefix_weight * (1.0 - jaro)
}

/// Levenshtein edit distance between two strings.
pub fn levenshtein_distance(s1: &str, s2: &str) -> usize {
    let a: Vec<char> = s1.chars().collect();
    let b: Vec<char> = s2.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }

    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];

    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[derive(Clone, Debug)]
pub struct PlateObservation {
    pub plate: String,
    pub score: f64,
}

/// Groups similar readings and returns the most confident one of the largest
/// group.
pub fn cluster_representative(
    plates: &[PlateObservation],
    cluster_threshold: f64,
) -> Option<&PlateObservation> {
    let mut clusters: Vec<Vec<&PlateObservation>> = Vec::new();
    for plate in plates {
        let fits = |cluster: &&mut Vec<&PlateObservation>| {
            let total: f64 = cluster
                .iter()
                .map(|p| jaro_winkler_similarity(&plate.plate, &p.plate, 0.1))
                .sum();
            total / cluster.len() as f64 >= cluster_threshold
        };
        match clusters.iter_mut().find(fits) {
            Some(cluster) => cluster.push(plate),
            None => clusters.push(vec![plate]),
        }
    }

    // max_by keeps the last of equals and the first one seen should win
    let best = |cluster: &[&PlateObservation]| cluster.iter().map(|p| p.score).fold(0.0, f64::max);
    let cluster = clusters.iter().rev().max_by(|a, b| {
        a.len()
            .cmp(&b.len())
            .then_with(|| best(a).total_cmp(&best(b)))
    })?;
    cluster
        .iter()
        .rev()
        .max_by(|a, b| a.score.total_cmp(&b.score))
        .copied()
}

/// Apply configured character replacement rules (`pattern -> replacement`).
pub fn apply_replace_rules(plate: &str, rules: &[(String, String)]) -> String {
    let mut out = plate.to_string();
    for (pat, rep) in rules {
        if pat.is_empty() {
            continue;
        }
        if let Ok(re) = Regex::new(pat) {
            let rep = rep.replace('$', "$$");
            let rep = PYTHON_GROUP.replace_all(&rep, "$${$1$2}");
            out = re.replace_all(&out, rep.as_ref()).into_owned();
        }
    }
    out
}

/// Check `min_plate_length` and optional `format` regex.
pub fn passes_plate_filters(plate: &str, min_length: usize, format_regex: Option<&str>) -> bool {
    if plate.chars().count() < min_length {
        return false;
    }
    if let Some(pat) = format_regex
        && !pat.is_empty()
        && let Ok(re) = Regex::new(&format!("^(?:{pat})$"))
        && !re.is_match(plate)
    {
        return false;
    }
    true
}

/// Match a recognized plate against `known_plates` (`label -> [patterns]`).
/// Supports exact match, regex pattern match, and Levenshtein edit distance `<= match_distance`.
pub fn match_known_plate(
    plate: &str,
    known_plates: &HashMap<String, Vec<String>>,
    match_distance: usize,
) -> Option<String> {
    let mut labels: Vec<&String> = known_plates.keys().collect();
    labels.sort();
    let matches = |pat: &String| {
        Regex::new(&format!("^(?:{pat})$")).map_or(pat == plate, |re| re.is_match(plate))
    };
    if let Some(label) = labels
        .iter()
        .find(|l| known_plates[**l].iter().any(matches))
    {
        return Some((*label).clone());
    }
    labels
        .into_iter()
        .flat_map(|label| known_plates[label].iter().map(move |pat| (label, pat)))
        .map(|(label, pat)| (levenshtein_distance(plate, pat), label))
        .filter(|(distance, _)| *distance <= match_distance)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, label)| label.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jaro_winkler_and_levenshtein() {
        assert!((jaro_winkler_similarity("ABC123", "ABC123", 0.1) - 1.0).abs() < 1e-9);
        assert!(jaro_winkler_similarity("ABC123", "ABC124", 0.1) > 0.9);
        assert_eq!(levenshtein_distance("ABC123", "ABC124"), 1);
        assert_eq!(levenshtein_distance("KITTEN", "SITTING"), 3);
    }

    #[test]
    fn rules_and_formats_follow_python_regex() {
        let rules = [(r"(\w{3}) (\d+)".to_string(), r"\1-\2$".to_string())];
        assert_eq!(apply_replace_rules("ABC 123", &rules), "ABC-123$");
        assert!(passes_plate_filters("AB 12", 4, Some(r"[A-Z]{2} \d{2}")));
        assert!(!passes_plate_filters("AB 123", 4, Some(r"[A-Z]{2} \d{2}")));
    }

    #[test]
    fn known_plate_matching() {
        let known = HashMap::from([
            ("Family Car".to_string(), vec!["ABC123".to_string()]),
            ("Delivery".to_string(), vec!["^DLV[0-9]{3}$".to_string()]),
        ]);
        assert_eq!(
            match_known_plate("ABC124", &known, 1).as_deref(),
            Some("Family Car")
        );
        assert_eq!(match_known_plate("ABC124", &known, 0), None);
        assert_eq!(
            match_known_plate("DLV456", &known, 0).as_deref(),
            Some("Delivery")
        );
    }
}
