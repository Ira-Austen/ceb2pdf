use ceb2pdf_core::{
    ceb::{CebFile, SEC_PLUGIN},
    cebx::{crypto::CebxLocalSecurity, xml::parse_plain_xml},
};

#[test]
fn plugin_iterator_yields_the_indexed_payload() {
    let raw = b"Founder CEB 2.50\x11\0\0\0\x01\0\xff\0\0\0\0\0\0\0\0\x27\0\0\0\x03\0\0\0abc";
    let ceb = CebFile::parse(raw).unwrap();
    let mut plugins = ceb.plugin_sections();
    let (section, payload) = plugins.next().unwrap();
    assert_eq!(section.section_type, SEC_PLUGIN);
    assert_eq!((section.offset, section.size), (39, 3));
    assert_eq!(payload, b"abc");
    assert!(plugins.next().is_none());
}

#[test]
fn segment_components_are_normalized_during_parsing() {
    let xml = br#"<Security><LocalSecurity/><SegmentDescription><SegmentTable>
        <Segment SegID="3">
            <Component>Doc_1\Res\Title.XML</Component>
            <Component> /Doc_1/./Pages/ </Component>
        </Segment>
    </SegmentTable></SegmentDescription></Security>"#;
    let node = parse_plain_xml(xml).unwrap();
    let metadata = CebxLocalSecurity::parse(&node, None, 1, 2).unwrap();
    assert_eq!(metadata.segments.len(), 1);
    assert_eq!(metadata.segments[0].seg_id, 3);
    assert_eq!(
        metadata.segments[0].components_lower,
        ["/doc_1/res/title.xml", "/doc_1/pages"]
    );
}
