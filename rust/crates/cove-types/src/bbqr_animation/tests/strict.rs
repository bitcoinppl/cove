//! Inspect RFC 1951 tokens independently of the inflater's output-buffer behavior
use flate2::{Decompress, FlushDecompress, Status};

struct Bits<'a>(&'a [u8], usize);
impl Bits<'_> {
    fn take(&mut self, n: usize) -> usize {
        let mut v = 0;
        for i in 0..n {
            v |= (((self.0[self.1 / 8] >> (self.1 % 8)) & 1) as usize) << i;
            self.1 += 1;
        }
        v
    }
}

// canonical Huffman codes, most significant code bit first
struct Tree([Vec<usize>; 16]);
impl Tree {
    fn new(lens: &[usize]) -> Self {
        let mut t = Self(Default::default());
        for (i, &l) in lens.iter().enumerate() {
            if l != 0 {
                t.0[l].push(i)
            }
        }
        t
    }
    fn symbol(&self, b: &mut Bits) -> usize {
        let mut k = 0;
        for row in &self.0[1..] {
            k = k * 2 + b.take(1);
            if k < row.len() {
                return row[k];
            }
            k -= row.len();
        }
        panic!("invalid Huffman code")
    }
}

fn dynamic(b: &mut Bits) -> (Tree, Tree) {
    let (l, d, c) = (b.take(5) + 257, b.take(5) + 1, b.take(4) + 4);
    let mut lengths = [0; 19];
    for &idx in &[16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15][..c] {
        lengths[idx] = b.take(3);
    }

    let codes = Tree::new(&lengths);
    let mut all = Vec::new();
    while all.len() < l + d {
        let (v, n) = match codes.symbol(b) {
            16 => (*all.last().unwrap(), 3 + b.take(2)),
            17 => (0, 3 + b.take(3)),
            18 => (0, 11 + b.take(7)),
            v => (v, 1),
        };

        all.resize(all.len() + n, v);
    }

    assert_eq!(all.len(), l + d);
    (Tree::new(&all[..l]), Tree::new(&all[l..]))
}

fn tokens(raw: &[u8]) -> (usize, usize) {
    let mut b = Bits(raw, 0);
    let (mut written, mut far) = (0, 0);
    loop {
        let last = b.take(1);
        let kind = b.take(2);
        if kind == 0 {
            b.1 = b.1.next_multiple_of(8);
            let len = b.take(16);
            assert_eq!(b.take(16) ^ len, 65535);
            b.1 += len * 8;
            written += len;
        } else {
            let (lit, dist) = match kind {
                1 => (
                    Tree::new(&[&[8; 144][..], &[9; 112], &[7; 24], &[8; 8]].concat()),
                    Tree::new(&[5; 32]),
                ),
                2 => dynamic(&mut b),
                _ => panic!("reserved block"),
            };

            loop {
                match lit.symbol(&mut b) {
                    0..=255 => written += 1,
                    256 => break,
                    x @ 257..=285 => {
                        let i = x - 257;
                        let length =
                            [
                                3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43,
                                51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
                            ][i] + b.take(if i == 28 { 0 } else { (i / 4).saturating_sub(1) });
                        let s = dist.symbol(&mut b);
                        assert!(s < 30);
                        let extra = (s / 2).saturating_sub(1);
                        let delta =
                            if s < 4 { s + 1 } else { 1 + ((2 + s % 2) << extra) + b.take(extra) };
                        assert!(delta <= written);
                        far = far.max(delta);
                        written += length;
                    }
                    _ => panic!("reserved length"),
                }
            }
        }

        if last == 1 {
            break;
        }
    }

    assert_eq!(b.1.div_ceil(8), raw.len());
    (written, far)
}

pub(crate) fn check(raw: &[u8], data: &[u8]) -> usize {
    let (size, distance) = tokens(raw);
    assert_eq!(size, data.len());
    assert!(distance <= 1024, "invalid distance {distance}");
    let mut out = vec![0; size + 1];
    let mut z = Decompress::new_with_window_bits(false, 10);
    assert_eq!(z.decompress(raw, &mut out, FlushDecompress::Finish).unwrap(), Status::StreamEnd);
    assert_eq!(z.total_in() as usize, raw.len());
    assert_eq!(&out[..z.total_out() as usize], data);
    distance
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boundary() {
        // stored bytes followed by a fixed block with length 3 and one distance
        for (distance, symbol, extra, width) in [(1024, 19u8, 255usize, 8), (1025, 20, 0, 9)] {
            let mut stream = vec![0, 1, 4, 254, 251];
            stream.resize(1030, 0);
            let mut bits = Vec::new();
            for (v, n) in [
                (3, 3),
                (64, 7),
                ((symbol.reverse_bits() >> 3) as usize, 5),
                (extra, width),
                (0, 7),
            ] {
                bits.extend((0..n).map(|i| ((v >> i) & 1) as u8));
            }

            for chunk in bits.chunks(8) {
                stream.push(chunk.iter().enumerate().fold(0, |a, (i, x)| a | (x << i)));
            }
            assert_eq!(tokens(&stream), (1028, distance));
            if distance == 1024 {
                assert_eq!(check(&stream, &[0; 1028]), 1024)
            } else {
                assert!(std::panic::catch_unwind(|| check(&stream, &[0; 1028])).is_err());
            }
        }
    }
}
