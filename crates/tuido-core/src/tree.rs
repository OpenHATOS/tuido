//! Build the nested view of a list from the flat rows the service returns.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::model::Todo;

/// A todo with its children, siblings ordered by `position`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TodoNode {
    #[serde(flatten)]
    pub todo: Todo,
    pub children: Vec<TodoNode>,
}

/// Nest `todos` by `parent_id`. A todo whose parent is missing becomes a root.
pub fn build_tree(todos: Vec<Todo>) -> Vec<TodoNode> {
    let ids: HashSet<String> = todos.iter().map(|t| t.id.clone()).collect();
    let mut by_parent: HashMap<Option<String>, Vec<Todo>> = HashMap::new();
    for t in todos {
        let parent = t.parent_id.clone().filter(|p| ids.contains(p));
        by_parent.entry(parent).or_default().push(t);
    }
    fn build(
        parent: Option<String>,
        by_parent: &mut HashMap<Option<String>, Vec<Todo>>,
    ) -> Vec<TodoNode> {
        let mut kids = by_parent.remove(&parent).unwrap_or_default();
        kids.sort_by(|a, b| {
            a.position
                .cmp(&b.position)
                .then_with(|| a.created_at.cmp(&b.created_at))
        });
        kids.into_iter()
            .map(|todo| {
                let children = build(Some(todo.id.clone()), by_parent);
                TodoNode { todo, children }
            })
            .collect()
    }
    build(None, &mut by_parent)
}

/// Depth-first `(depth, node)` pairs, skipping the children of nodes for
/// which `folded(id)` is true.
pub fn flatten<'a>(
    roots: &'a [TodoNode],
    folded: &dyn Fn(&str) -> bool,
) -> Vec<(usize, &'a TodoNode)> {
    fn walk<'a>(
        nodes: &'a [TodoNode],
        depth: usize,
        folded: &dyn Fn(&str) -> bool,
        out: &mut Vec<(usize, &'a TodoNode)>,
    ) {
        for n in nodes {
            out.push((depth, n));
            if !folded(&n.todo.id) {
                walk(&n.children, depth + 1, folded, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(roots, 0, folded, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Status, Todo};
    use chrono::Utc;

    fn t(id: &str, parent: Option<&str>, pos: i64) -> Todo {
        Todo {
            id: id.into(),
            list_id: "l".into(),
            parent_id: parent.map(Into::into),
            title: id.into(),
            note: None,
            status: Status::Pending,
            position: pos,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            created_by: "u".into(),
            updated_by: "u".into(),
            url: None,
            description: None,
            blocked_by: Vec::new(),
            waiting_on: Vec::new(),
            claimed_by: None,
        }
    }

    fn ids(nodes: &[TodoNode]) -> Vec<String> {
        nodes.iter().map(|n| n.todo.id.clone()).collect()
    }

    #[test]
    fn builds_nested_sorted_tree() {
        let todos = vec![
            t("b", None, 1),
            t("a2", Some("a"), 1),
            t("a", None, 0),
            t("a1", Some("a"), 0),
        ];
        let roots = build_tree(todos);
        assert_eq!(ids(&roots), ["a", "b"]);
        assert_eq!(ids(&roots[0].children), ["a1", "a2"]);
        assert!(roots[1].children.is_empty());
    }

    #[test]
    fn orphans_become_roots() {
        let roots = build_tree(vec![t("x", Some("gone"), 5), t("a", None, 0)]);
        assert_eq!(ids(&roots), ["a", "x"]);
    }

    #[test]
    fn flatten_is_depth_first_with_depths() {
        let roots = build_tree(vec![
            t("a", None, 0),
            t("a1", Some("a"), 0),
            t("a1x", Some("a1"), 0),
            t("b", None, 1),
        ]);
        let flat: Vec<_> = flatten(&roots, &|_| false)
            .into_iter()
            .map(|(d, n)| (d, n.todo.id.clone()))
            .collect();
        assert_eq!(
            flat,
            [
                (0, "a".into()),
                (1, "a1".into()),
                (2, "a1x".into()),
                (0, "b".into())
            ]
        );
        let folded: Vec<_> = flatten(&roots, &|id| id == "a")
            .into_iter()
            .map(|(_, n)| n.todo.id.clone())
            .collect();
        assert_eq!(folded, ["a", "b"]);
    }
}
