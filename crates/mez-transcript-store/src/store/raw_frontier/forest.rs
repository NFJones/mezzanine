//! Append-only binary forest over physical frames. The frontier commits one
//! peak per set bit of the row count. A point read proves its path to that
//! peak (at most 62 siblings); neither offsets nor sibling nodes are trusted.
//! All nodes can be reconstructed by streaming the original framed RAW.

use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Forest(Vec<Hash>);

fn parent(left: Hash, right: Hash) -> Hash {
    Sha256::new()
        .chain_update(b"mez-raw-node/1\0")
        .chain_update(left)
        .chain_update(right)
        .finalize()
        .into()
}

pub(super) fn leaf(seq: u64, start: u64, end: u64, previous: Hash, seal: Hash) -> Hash {
    Sha256::new()
        .chain_update(b"mez-raw-leaf/1\0")
        .chain_update(seq.to_le_bytes())
        .chain_update(start.to_le_bytes())
        .chain_update(end.to_le_bytes())
        .chain_update(previous)
        .chain_update(seal)
        .finalize()
        .into()
}

impl Forest {
    pub(super) fn read(bytes: Vec<u8>, count: u64) -> Result<Self> {
        if bytes.len() != count.count_ones() as usize * 32 {
            return Err(conflict());
        }
        Ok(Self(bytes.as_chunks::<32>().0.to_vec()))
    }

    pub(super) fn bytes(&self) -> &[u8] {
        self.0.as_flattened()
    }

    /// Peaks are ordered left to right, largest first. Merging equal-size
    /// neighbors costs fewer than two node writes per frame amortized.
    pub(super) fn push(&mut self, db: Option<&Connection>, seq: u64, mut hash: Hash) -> Result<()> {
        for height in 0..=seq.trailing_zeros() {
            if height > 0 {
                hash = parent(self.0.pop().ok_or_else(conflict)?, hash);
            }
            if let Some(db) = db {
                db.execute(
                    "INSERT INTO raw_nodes VALUES (?1,?2,?3)",
                    params![height, sql_position((seq - 1) >> height)?, hash],
                )?;
            }
        }
        self.0.push(hash);
        Ok(())
    }

    pub(super) fn verify(
        &self,
        db: &Connection,
        count: u64,
        seq: u64,
        mut hash: Hash,
    ) -> Result<()> {
        if seq == 0 || seq > count {
            return Err(conflict());
        }
        let mut index = seq - 1;
        let height = (count ^ index).ilog2();
        #[cfg(test)]
        WORK.with_borrow_mut(|w| w.siblings += u64::from(height));
        let peak = (count >> (height + 1)).count_ones() as usize;
        let mut query = db.prepare("SELECT hash FROM raw_nodes WHERE height=?1 AND slot=?2")?;
        for level in 0..height {
            let sibling: Hash =
                query.query_row(params![level, sql_position(index ^ 1)?], |row| row.get(0))?;
            hash = if index & 1 == 0 {
                parent(hash, sibling)
            } else {
                parent(sibling, hash)
            };
            index >>= 1;
        }
        if self.0.get(peak) != Some(&hash) {
            return Err(conflict());
        }
        Ok(())
    }
}
