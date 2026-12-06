//! OpenCode render facts for a record-ordinal range.

use super::*;

/// `source_ordinals` pairs each part's source offset with the ordinal of its
/// raw record, in offset order.
pub(crate) fn opencode_provider_facts_for_range(
    parse_result: &ParseResult,
    source_ordinals: &[(u64, u64)],
    range_start: u64,
    range_end: u64,
) -> Result<Vec<StorageV2ProviderFact>> {
    let source_ordinals: HashMap<u64, u64> = source_ordinals.iter().copied().collect();
    let mut facts = Vec::new();
    for fact in &parse_result.provider_facts {
        let ordinal = if fact.kind == "delegation.metadata" && fact.source_offset == 0 {
            // Session metadata facts are anchored to the synthetic session
            // record; part facts with offset zero still use the source map.
            0
        } else {
            *source_ordinals
                .get(&fact.source_offset)
                .context("OpenCode provider fact is not covered by a raw part record")?
        };
        if ordinal < range_start
            || ordinal >= range_end
            || facts.iter().any(|existing: &StorageV2ProviderFact| {
                existing.kind == fact.kind && existing.source_position == ordinal
            })
        {
            continue;
        }
        facts.push(StorageV2ProviderFact {
            kind: fact.kind.clone(),
            at: fact.at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            source_position: ordinal,
            payload: fact.payload.clone(),
        });
    }
    Ok(facts)
}

pub(crate) fn opencode_media_objects_for_range(
    parse_result: &ParseResult,
    source_ordinals: &[(u64, u64)],
    range_start: u64,
    range_end: u64,
) -> Result<Vec<ParsedMediaObject>> {
    let source_ordinals: HashMap<u64, u64> = source_ordinals.iter().copied().collect();
    let mut result = Vec::new();
    for media in &parse_result.media_objects {
        let ordinal = source_ordinals
            .get(&media.source_offset)
            .copied()
            .context("OpenCode media is not covered by a raw part record")?;
        if ordinal >= range_start && ordinal < range_end {
            let mut mapped = media.clone();
            mapped.source_offset = ordinal;
            result.push(mapped);
        }
    }
    Ok(result)
}
