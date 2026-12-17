use std::path::PathBuf;

// Index zero is the staging root. An index remains valid after its parent is popped;
// neither a queued directory nor the component arena owns a copy of its ancestry.
pub(super) struct Frontier {
    components: Vec<(usize, Box<str>)>,
    pending: Vec<(String, usize)>,
}
impl Frontier {
    pub fn new(id: String) -> Self {
        Self {
            components: Vec::new(),
            pending: vec![(id, 0)],
        }
    }
    pub fn push(&mut self, parent: usize, name: &str, id: String) {
        self.components.push((parent, name.into()));
        self.pending.push((id, self.components.len()));
    }
    pub fn pop(&mut self) -> Option<(String, usize)> {
        self.pending.pop()
    }
    pub fn relative(&self, mut index: usize) -> PathBuf {
        let mut names = Vec::new();
        while index != 0 {
            let (parent, name) = &self.components[index - 1];
            names.push(name.as_ref());
            index = *parent;
        }
        names.into_iter().rev().collect()
    }
    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.components.capacity() * size_of::<(usize, Box<str>)>()
            + self.pending.capacity() * size_of::<(String, usize)>()
            + self.components.iter().map(|(_, n)| n.len()).sum::<usize>()
            + self
                .pending
                .iter()
                .map(|(id, _)| id.capacity())
                .sum::<usize>()
    }
}

#[test]
fn waiting_folders_share_their_deep_prefix() {
    let leaves = std::env::var("SSYNC_TEST_FRONTIER_LEAVES")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(2048usize);
    let mut frontier = Frontier::new("0".repeat(32));
    let (_, mut parent) = frontier.pop().unwrap();
    let component = "x".repeat(255);
    for _ in 0..256 {
        frontier.push(parent, &component, "1".repeat(32));
        parent = frontier.pop().unwrap().1;
    }
    for leaf in 0..leaves {
        frontier.push(parent, &format!("{leaf:08}"), format!("{leaf:032x}"));
    }
    let bytes = frontier.retained_bytes();
    eprintln!("leaves={leaves} retained frontier bytes={bytes}");
    assert!(
        bytes < (leaves + 256) * 512,
        "common prefix duplicated: {bytes} bytes"
    );
    let (_, leaf) = frontier.pop().unwrap();
    assert_eq!(frontier.relative(leaf).components().count(), 257);
}
