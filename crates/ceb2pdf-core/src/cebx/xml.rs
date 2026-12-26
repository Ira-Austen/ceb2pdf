use std::collections::HashMap;
use std::io::Read;

use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;

#[derive(Debug, Clone, Default)]
pub struct XmlNode {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| c.name == name)
    }
}

pub fn parse_cebx_xml(raw: &[u8], schemas: &[BsgSchema]) -> Result<XmlNode> {
    if raw.len() >= 5 && &raw[0..5] == b"??SXC" {
        if raw.len() < 51 {
            bail!("CEBX SXC binary XML truncated ({} bytes)", raw.len());
        }
        let guid: [u8; 16] = raw[9..25].try_into().unwrap();
        let schema = schemas
            .iter()
            .find(|s| s.guid == guid)
            .or_else(|| schemas.first())
            .context("No BSG schema available to decode CEBX SXC binary XML")?;
        decode_sxc(raw, schema)
    } else {
        parse_plain_xml(raw)
    }
}

pub fn parse_plain_xml(raw: &[u8]) -> Result<XmlNode> {
    let bytes = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    let src = std::str::from_utf8(bytes).context("CEBX XML is not valid UTF-8")?;
    let mut parser = XmlParser { src, pos: 0 };
    parser.parse_document()
}

struct XmlParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> XmlParser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_ascii_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn skip_misc(&mut self) {
        loop {
            self.skip_ws();
            let r = self.rest();
            if r.starts_with("<?") {
                if let Some(end) = r.find("?>") {
                    self.pos += end + 2;
                } else {
                    self.pos = self.src.len();
                    break;
                }
            } else if r.starts_with("<!--") {
                if let Some(end) = r.find("-->") {
                    self.pos += end + 3;
                } else {
                    self.pos = self.src.len();
                    break;
                }
            } else if r.starts_with("<!DOCTYPE") {
                let mut depth = 0usize;
                let mut i = 0usize;
                let bytes = r.as_bytes();
                while i < bytes.len() {
                    if bytes[i] == b'[' {
                        depth += 1;
                    } else if bytes[i] == b']' {
                        depth = depth.saturating_sub(1);
                    } else if bytes[i] == b'>' && depth == 0 {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                self.pos += i;
            } else {
                break;
            }
        }
    }

    fn parse_document(&mut self) -> Result<XmlNode> {
        self.skip_misc();
        self.parse_element()
    }

    fn parse_name(&mut self) -> String {
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_ascii_whitespace() || matches!(ch, '=' | '/' | '>' | '<' | '?') {
                break;
            }
            self.pos += ch.len_utf8();
        }
        let raw_name = &self.src[start..self.pos];
        // Strip optional XML namespace prefix if present (keeps local tag name consistent with BSG)
        raw_name.to_string()
    }

    fn parse_attr_value(&mut self) -> Result<String> {
        self.skip_ws();
        let quote = self
            .rest()
            .chars()
            .next()
            .context("Unexpected EOF in XML attribute value")?;
        if quote != '"' && quote != '\'' {
            bail!("Expected quote for XML attribute value, got {:?}", quote);
        }
        self.pos += 1;
        let start = self.pos;
        let rel_end = self
            .rest()
            .find(quote)
            .context("Unterminated XML attribute value")?;
        let raw_val = &self.src[start..start + rel_end];
        self.pos += rel_end + 1;
        Ok(unescape_xml(raw_val))
    }

    fn parse_element(&mut self) -> Result<XmlNode> {
        if !self.rest().starts_with('<') {
            bail!("Expected '<' at byte offset {}", self.pos);
        }
        self.pos += 1;
        let name = self.parse_name();
        if name.is_empty() {
            bail!("Empty XML element name at byte offset {}", self.pos);
        }

        let mut attrs = Vec::new();
        let self_closing;
        loop {
            self.skip_ws();
            let r = self.rest();
            if r.starts_with("/>") {
                self.pos += 2;
                self_closing = true;
                break;
            } else if r.starts_with('>') {
                self.pos += 1;
                self_closing = false;
                break;
            } else if r.is_empty() {
                bail!("Unterminated start tag <{}>", name);
            }
            let k = self.parse_name();
            if k.is_empty() {
                bail!("Invalid attribute name in <{}>", name);
            }
            self.skip_ws();
            if self.rest().starts_with('=') {
                self.pos += 1;
                let v = self.parse_attr_value()?;
                attrs.push((k, v));
            } else {
                attrs.push((k, String::new()));
            }
        }

        let mut text = String::new();
        let mut children = Vec::new();

        if !self_closing {
            loop {
                let r = self.rest();
                if r.is_empty() {
                    bail!("Unclosed XML element <{}>", name);
                }
                if r.starts_with("</") {
                    self.pos += 2;
                    let _close = self.parse_name();
                    if let Some(gt) = self.rest().find('>') {
                        self.pos += gt + 1;
                    } else {
                        self.pos = self.src.len();
                    }
                    break;
                } else if r.starts_with("<!--") {
                    if let Some(end) = r.find("-->") {
                        self.pos += end + 3;
                    } else {
                        self.pos = self.src.len();
                        break;
                    }
                } else if r.starts_with("<![CDATA[") {
                    let after = &r[9..];
                    if let Some(end) = after.find("]]>") {
                        text.push_str(&after[..end]);
                        self.pos += 9 + end + 3;
                    } else {
                        text.push_str(after);
                        self.pos = self.src.len();
                        break;
                    }
                } else if r.starts_with("<?") {
                    if let Some(end) = r.find("?>") {
                        self.pos += end + 2;
                    } else {
                        self.pos = self.src.len();
                        break;
                    }
                } else if r.starts_with('<') {
                    children.push(self.parse_element()?);
                } else {
                    let next_lt = r.find('<').unwrap_or(r.len());
                    let chunk = &r[..next_lt];
                    text.push_str(&unescape_xml(chunk));
                    self.pos += next_lt;
                }
            }
        }

        // Preserve whitespace-only text inside TextCode elements (e.g. `<TextCode> </TextCode>`).
        if !children.is_empty() && text.trim().is_empty() {
            text.clear();
        }

        Ok(XmlNode {
            name,
            attrs,
            text,
            children,
        })
    }
}

fn unescape_xml(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let ent = &after[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&ent[2..], 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Ok(code) = ent[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                other => {
                    out.push('&');
                    out.push_str(other);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone)]
enum BsgNode {
    Attr {
        name: String,
        dtype: u8,
        required: bool,
    },
    Elem {
        name: String,
        dtype: u8,
        min_occ: u32,
        max_occ: u32,
        attrs: Vec<usize>,
        children: Vec<usize>,
    },
    Seq {
        min_occ: u32,
        max_occ: u32,
        children: Vec<usize>,
    },
    Choice {
        min_occ: u32,
        max_occ: u32,
        children: Vec<usize>,
    },
}

impl BsgNode {
    fn min_occ(&self) -> u32 {
        match self {
            BsgNode::Attr { .. } => 0,
            BsgNode::Elem { min_occ, .. } => *min_occ,
            BsgNode::Seq { min_occ, .. } => *min_occ,
            BsgNode::Choice { min_occ, .. } => *min_occ,
        }
    }

    fn max_occ(&self) -> u32 {
        match self {
            BsgNode::Attr { .. } => 1,
            BsgNode::Elem { max_occ, .. } => *max_occ,
            BsgNode::Seq { max_occ, .. } => *max_occ,
            BsgNode::Choice { max_occ, .. } => *max_occ,
        }
    }

    fn name(&self) -> &str {
        match self {
            BsgNode::Attr { name, .. } | BsgNode::Elem { name, .. } => name.as_str(),
            _ => "",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BsgSchema {
    pub guid: [u8; 16],
    nodes: Vec<BsgNode>,
    roots_sorted: Vec<usize>,
}

impl BsgSchema {
    pub fn parse(bsg: &[u8]) -> Result<Self> {
        if bsg.len() < 0x2A || &bsg[0..5] != b"@CEBX" {
            bail!("Invalid CEBX BSG schema header");
        }
        let guid: [u8; 16] = bsg[0x16..0x26].try_into().unwrap();
        let mut pos = 0x26usize;
        let count = read_u32_le(bsg, &mut pos)? as usize;
        let mut nodes = Vec::with_capacity(count);

        for i in 0..count {
            let kind = *bsg
                .get(pos)
                .with_context(|| format!("BSG truncated at node {}", i))?;
            pos += 1;
            match kind {
                1 => {
                    let name = read_utf16le_len_str(bsg, &mut pos)?;
                    let dtype = read_u8(bsg, &mut pos)?;
                    let req = read_u8(bsg, &mut pos)? != 0;
                    nodes.push(BsgNode::Attr {
                        name,
                        dtype,
                        required: req,
                    });
                }
                2 => {
                    let name = read_utf16le_len_str(bsg, &mut pos)?;
                    let dtype = read_u8(bsg, &mut pos)?;
                    let min_occ = read_u32_le(bsg, &mut pos)?;
                    let max_occ = read_u32_le(bsg, &mut pos)?;
                    let _flag = read_u8(bsg, &mut pos)?;
                    let ac = read_u32_le(bsg, &mut pos)? as usize;
                    let mut attrs = Vec::with_capacity(ac);
                    for _ in 0..ac {
                        attrs.push(read_u32_le(bsg, &mut pos)? as usize);
                    }
                    let cc = read_u32_le(bsg, &mut pos)? as usize;
                    let mut children = Vec::with_capacity(cc);
                    for _ in 0..cc {
                        children.push(read_u32_le(bsg, &mut pos)? as usize);
                    }
                    nodes.push(BsgNode::Elem {
                        name,
                        dtype,
                        min_occ,
                        max_occ,
                        attrs,
                        children,
                    });
                }
                3 => {
                    let min_occ = read_u32_le(bsg, &mut pos)?;
                    let max_occ = read_u32_le(bsg, &mut pos)?;
                    let cc = read_u32_le(bsg, &mut pos)? as usize;
                    let mut children = Vec::with_capacity(cc);
                    for _ in 0..cc {
                        children.push(read_u32_le(bsg, &mut pos)? as usize);
                    }
                    nodes.push(BsgNode::Seq {
                        min_occ,
                        max_occ,
                        children,
                    });
                }
                4 => {
                    let min_occ = read_u32_le(bsg, &mut pos)?;
                    let max_occ = read_u32_le(bsg, &mut pos)?;
                    let cc = read_u32_le(bsg, &mut pos)? as usize;
                    let mut children = Vec::with_capacity(cc);
                    for _ in 0..cc {
                        children.push(read_u32_le(bsg, &mut pos)? as usize);
                    }
                    nodes.push(BsgNode::Choice {
                        min_occ,
                        max_occ,
                        children,
                    });
                }
                other => bail!("Unsupported BSG node kind {} at index {}", other, i),
            }
        }

        let tcount = read_u32_le(bsg, &mut pos)? as usize;
        let mut roots_sorted = Vec::with_capacity(tcount);
        for _ in 0..tcount {
            let idx = read_u32_le(bsg, &mut pos)? as usize;
            if idx >= nodes.len() {
                bail!("BSG root index {} out of range ({})", idx, nodes.len());
            }
            roots_sorted.push(idx);
        }
        roots_sorted.sort_by(|&a, &b| nodes[a].name().cmp(nodes[b].name()));

        Ok(Self {
            guid,
            nodes,
            roots_sorted,
        })
    }
}

pub fn decode_sxc(raw: &[u8], schema: &BsgSchema) -> Result<XmlNode> {
    if raw.len() < 51 || &raw[0..5] != b"??SXC" {
        bail!("Invalid CEBX SXC header");
    }
    let so0 = u32::from_le_bytes(raw[27..31].try_into().unwrap()) as usize;
    let sl0 = u32::from_le_bytes(raw[31..35].try_into().unwrap()) as usize;
    let so1 = u32::from_le_bytes(raw[35..39].try_into().unwrap()) as usize;
    let sl1 = u32::from_le_bytes(raw[39..43].try_into().unwrap()) as usize;
    let so2 = u32::from_le_bytes(raw[43..47].try_into().unwrap()) as usize;
    let sl2 = u32::from_le_bytes(raw[47..51].try_into().unwrap()) as usize;

    let s0 = zlib_decompress_slice(raw, so0, sl0, "SXC stream 0")?;
    if sl2 < 2 {
        bail!("SXC stream 2 too short");
    }
    let s2_bytes = zlib_decompress_slice(raw, so2 + 2, sl2 - 2, "SXC stream 2")?;
    if s2_bytes.len() % 4 != 0 || s2_bytes.len() < 8 {
        bail!("SXC stream 2 metadata malformed");
    }
    let vals: Vec<u32> = s2_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();

    let n_single = vals[0] as usize;
    let n_grouped = vals[1] as usize;
    let mut vi = 2usize;
    let mut cpos = so1;
    let s1_end = so1
        .checked_add(sl1)
        .context("SXC stream 1 offset overflow")?;
    if s1_end > raw.len() {
        bail!("SXC stream 1 out of bounds");
    }

    let mut cols: HashMap<u32, (Vec<u8>, usize)> = HashMap::new();
    for _ in 0..n_single {
        if vi + 2 > vals.len() {
            bail!("SXC single-column table truncated");
        }
        let nid = vals[vi];
        let clen = vals[vi + 1] as usize;
        vi += 2;
        let data = zlib_decompress_slice(raw, cpos, clen, "SXC single column")?;
        cpos += clen;
        cols.insert(nid, (data, 0));
    }

    for _ in 0..n_grouped {
        if vi + 2 > vals.len() {
            bail!("SXC grouped-column header truncated");
        }
        let ncols = vals[vi] as usize;
        let clen = vals[vi + 1] as usize;
        vi += 2;
        let part_data = zlib_decompress_slice(raw, cpos, clen, "SXC grouped columns")?;
        cpos += clen;
        let mut ppos = 0usize;
        for _ in 0..ncols {
            if vi + 2 > vals.len() {
                bail!("SXC grouped-column entry truncated");
            }
            let nid = vals[vi];
            let blen = vals[vi + 1] as usize;
            vi += 2;
            let end = ppos
                .checked_add(blen)
                .context("SXC grouped column slice overflow")?;
            if end > part_data.len() {
                bail!("SXC column {} slice out of bounds", nid);
            }
            cols.insert(nid, (part_data[ppos..end].to_vec(), 0));
            ppos = end;
        }
    }

    let mut decoder = SxcDecoder {
        schema,
        s0: &s0,
        pos: 0,
        cols,
    };
    let root_idx = decoder.read_u8()? as usize;
    let root_nid = *schema
        .roots_sorted
        .get(root_idx)
        .with_context(|| format!("SXC root index {} out of range", root_idx))?;
    decoder.decode_elem(root_nid)
}

struct SxcDecoder<'a> {
    schema: &'a BsgSchema,
    s0: &'a [u8],
    pos: usize,
    cols: HashMap<u32, (Vec<u8>, usize)>,
}

impl<'a> SxcDecoder<'a> {
    fn read_u8(&mut self) -> Result<u8> {
        let b = *self
            .s0
            .get(self.pos)
            .context("SXC stream 0 unexpected EOF")?;
        self.pos += 1;
        Ok(b)
    }

    fn read_varint(&mut self) -> Result<usize> {
        let b = self.read_u8()? as usize;
        if b < 0x80 {
            Ok(b)
        } else if b < 0xC0 {
            let b2 = self.read_u8()? as usize;
            Ok(((b & 0x3F) << 8) | b2)
        } else if b < 0xE0 {
            let b2 = self.read_u8()? as usize;
            let b3 = self.read_u8()? as usize;
            Ok(((b & 0x1F) << 16) | (b2 << 8) | b3)
        } else if b < 0xF0 {
            let b2 = self.read_u8()? as usize;
            let b3 = self.read_u8()? as usize;
            let b4 = self.read_u8()? as usize;
            Ok(((b & 0x0F) << 24) | (b2 << 16) | (b3 << 8) | b4)
        } else {
            let b2 = self.read_u8()? as usize;
            let b3 = self.read_u8()? as usize;
            let b4 = self.read_u8()? as usize;
            let b5 = self.read_u8()? as usize;
            Ok((b2 << 24) | (b3 << 16) | (b4 << 8) | b5)
        }
    }

    fn read_bitmask(&mut self, n: usize) -> Result<Vec<bool>> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let nbytes = (n + 7) / 8;
        let mut bits = Vec::with_capacity(n);
        for _ in 0..nbytes {
            let b = self.read_u8()?;
            for k in (0..8).rev() {
                if bits.len() < n {
                    bits.push(((b >> k) & 1) != 0);
                }
            }
        }
        Ok(bits)
    }

    fn read_val(&mut self, nid: u32, dtype: u8) -> Result<Option<String>> {
        let Some((buf, cur)) = self.cols.get_mut(&nid) else {
            return Ok(None);
        };
        let s = match dtype {
            0 => {
                if *cur + 1 > buf.len() {
                    bail!("SXC bool col {} exhausted", nid);
                }
                let v = buf[*cur] != 0;
                *cur += 1;
                if v {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            1 => {
                if *cur + 4 > buf.len() {
                    bail!("SXC i32 col {} exhausted", nid);
                }
                let v = i32::from_le_bytes(buf[*cur..*cur + 4].try_into().unwrap());
                *cur += 4;
                v.to_string()
            }
            2 => {
                if *cur + 4 > buf.len() {
                    bail!("SXC f32 col {} exhausted", nid);
                }
                let v = f32::from_le_bytes(buf[*cur..*cur + 4].try_into().unwrap());
                *cur += 4;
                format!("{}", v)
            }
            3 => {
                if *cur + 8 > buf.len() {
                    bail!("SXC f64 col {} exhausted", nid);
                }
                let v = f64::from_le_bytes(buf[*cur..*cur + 8].try_into().unwrap());
                *cur += 8;
                format!("{}", v)
            }
            4 => {
                let nul = buf[*cur..]
                    .iter()
                    .position(|&b| b == 0)
                    .with_context(|| format!("SXC string col {} missing NUL", nid))?;
                let v = String::from_utf8_lossy(&buf[*cur..*cur + nul]).into_owned();
                *cur += nul + 1;
                v
            }
            other => bail!("Unsupported SXC column dtype {}", other),
        };
        Ok(Some(s))
    }

    fn decode_elem(&mut self, nid: usize) -> Result<XmlNode> {
        let (name, dtype, attrs, children) = match &self.schema.nodes[nid] {
            BsgNode::Elem {
                name,
                dtype,
                attrs,
                children,
                ..
            } => (name.clone(), *dtype, attrs.clone(), children.clone()),
            _ => bail!("Expected BSG element node at {}", nid),
        };

        let opt_attrs: Vec<usize> = attrs
            .iter()
            .copied()
            .filter(|&a| matches!(self.schema.nodes[a], BsgNode::Attr { required: false, .. }))
            .collect();
        let opt_children: Vec<usize> = children
            .iter()
            .copied()
            .filter(|&c| self.schema.nodes[c].min_occ() == 0)
            .collect();

        let bits = self.read_bitmask(opt_attrs.len() + opt_children.len())?;

        let mut present_attrs: HashMap<usize, bool> = HashMap::new();
        for &a in &attrs {
            if matches!(self.schema.nodes[a], BsgNode::Attr { required: true, .. }) {
                present_attrs.insert(a, true);
            }
        }
        for (&a, &bit) in opt_attrs.iter().zip(bits.iter().take(opt_attrs.len())) {
            if bit {
                present_attrs.insert(a, true);
            }
        }

        let mut present_children: HashMap<usize, bool> = HashMap::new();
        for &c in &children {
            if self.schema.nodes[c].min_occ() > 0 {
                present_children.insert(c, true);
            }
        }
        for (&c, &bit) in opt_children.iter().zip(bits.iter().skip(opt_attrs.len())) {
            if bit {
                present_children.insert(c, true);
            }
        }

        let mut attr_vec = Vec::new();
        for a in attrs {
            if present_attrs.contains_key(&a) {
                if let BsgNode::Attr {
                    name: aname,
                    dtype: adtype,
                    ..
                } = &self.schema.nodes[a]
                {
                    let val = self.read_val(a as u32, *adtype)?.unwrap_or_default();
                    attr_vec.push((aname.clone(), val));
                }
            }
        }

        let text = if children.is_empty() {
            self.read_val(nid as u32, dtype)?.unwrap_or_default()
        } else {
            String::new()
        };

        let mut child_elems = Vec::new();
        for c in children {
            if present_children.contains_key(&c) {
                self.decode_child(c, &mut child_elems)?;
            }
        }

        Ok(XmlNode {
            name,
            attrs: attr_vec,
            text,
            children: child_elems,
        })
    }

    fn decode_child(&mut self, cid: usize, out: &mut Vec<XmlNode>) -> Result<()> {
        let max_occ = self.schema.nodes[cid].max_occ();
        let cnt = if max_occ == 1 { 1 } else { self.read_varint()? };
        match self.schema.nodes[cid].clone() {
            BsgNode::Elem { .. } => {
                for _ in 0..cnt {
                    out.push(self.decode_elem(cid)?);
                }
            }
            BsgNode::Choice { children, .. } => {
                for _ in 0..cnt {
                    let choice_idx = self.read_varint()?;
                    if choice_idx == 0 || choice_idx > children.len() {
                        bail!(
                            "SXC choice index {} out of range (1..={})",
                            choice_idx,
                            children.len()
                        );
                    }
                    let chosen = children[choice_idx - 1];
                    match self.schema.nodes[chosen] {
                        BsgNode::Elem { .. } => out.push(self.decode_elem(chosen)?),
                        _ => self.decode_child(chosen, out)?,
                    }
                }
            }
            BsgNode::Seq { children, .. } => {
                for _ in 0..cnt {
                    let opt: Vec<usize> = children
                        .iter()
                        .copied()
                        .filter(|&g| self.schema.nodes[g].min_occ() == 0)
                        .collect();
                    let bits = self.read_bitmask(opt.len())?;
                    let mut pres: HashMap<usize, bool> = HashMap::new();
                    for &g in &children {
                        if self.schema.nodes[g].min_occ() > 0 {
                            pres.insert(g, true);
                        }
                    }
                    for (&g, &bit) in opt.iter().zip(bits.iter()) {
                        if bit {
                            pres.insert(g, true);
                        }
                    }
                    for &g in &children {
                        if pres.contains_key(&g) {
                            self.decode_child(g, out)?;
                        }
                    }
                }
            }
            BsgNode::Attr { .. } => bail!("Unexpected attribute node {} in children", cid),
        }
        Ok(())
    }
}

fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8> {
    let b = *buf.get(*pos).context("BSG unexpected EOF")?;
    *pos += 1;
    Ok(b)
}

fn read_u32_le(buf: &[u8], pos: &mut usize) -> Result<u32> {
    if *pos + 4 > buf.len() {
        bail!("BSG unexpected EOF reading u32 at 0x{:x}", *pos);
    }
    let v = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    Ok(v)
}

fn read_utf16le_len_str(buf: &[u8], pos: &mut usize) -> Result<String> {
    let slen = read_u32_le(buf, pos)? as usize;
    let byte_len = slen
        .checked_mul(2)
        .context("BSG UTF-16 string length overflow")?;
    if *pos + byte_len > buf.len() {
        bail!("BSG UTF-16 string truncated at 0x{:x}", *pos);
    }
    let u16s: Vec<u16> = buf[*pos..*pos + byte_len]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    *pos += byte_len;
    Ok(String::from_utf16_lossy(&u16s))
}

fn zlib_decompress_slice(raw: &[u8], off: usize, len: usize, label: &str) -> Result<Vec<u8>> {
    let end = off
        .checked_add(len)
        .with_context(|| format!("{} offset overflow", label))?;
    if end > raw.len() {
        bail!("{} out of bounds ({}..{} > {})", label, off, end, raw.len());
    }
    let mut out = Vec::new();
    ZlibDecoder::new(&raw[off..end])
        .read_to_end(&mut out)
        .with_context(|| format!("Failed to decompress {}", label))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_xml_entities_cdata_and_whitespace() {
        let raw = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
            <!-- comment -->\
            <Root attr=\"a&amp;b\" q='&#x4E2D;'><TextCode x=\"1\"> </TextCode><Raw><![CDATA[<ok>&]]></Raw></Root>"
            .as_bytes();
        let node = parse_plain_xml(raw).unwrap();
        assert_eq!(node.name, "Root");
        assert_eq!(node.attr("attr"), Some("a&b"));
        assert_eq!(node.attr("q"), Some("中"));
        assert_eq!(node.child("TextCode").unwrap().text, " ");
        assert_eq!(node.child("Raw").unwrap().text, "<ok>&");
    }
}
