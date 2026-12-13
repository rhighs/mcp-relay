const MAX_SUGGESTIONS: usize = 3;

const MAX_DISTANCE: usize = 2;

fn distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (row, left) in left.chars().enumerate() {
        let mut current = vec![row + 1];
        for (column, right) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left != *right);
            current.push(
                substitution
                    .min(previous[column + 1] + 1)
                    .min(current[column] + 1),
            );
        }
        previous = current;
    }
    previous.last().copied().unwrap_or_default()
}

fn rank(name: &str, candidate: &str) -> Option<usize> {
    if candidate.starts_with(name) {
        return Some(0);
    }
    if candidate.contains(name) {
        return Some(1);
    }
    let distance = distance(name, candidate);
    (distance <= MAX_DISTANCE).then_some(2 + distance)
}

pub(crate) fn suggest<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut ranked: Vec<(usize, &str)> = candidates
        .filter_map(|candidate| rank(name, candidate).map(|rank| (rank, candidate)))
        .collect();
    ranked.sort_unstable();
    ranked
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(_, candidate)| candidate)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestions_rank_prefix_then_substring_then_distance() {
        let candidates = ["get_issue", "issue_get", "list_issues", "gist", "echo"];
        assert_eq!(
            suggest("get", candidates.into_iter()),
            ["get_issue", "issue_get", "gist"]
        );
        assert_eq!(
            suggest("issue", candidates.into_iter()),
            ["issue_get", "get_issue", "list_issues"]
        );
        assert_eq!(suggest("ecko", candidates.into_iter()), ["echo"]);
        assert!(suggest("zzzzzz", candidates.into_iter()).is_empty());
    }
}
