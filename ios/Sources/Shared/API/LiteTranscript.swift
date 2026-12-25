import Foundation

/// A transcript answer carries every event and all conversation text, but
/// sends each tool body as the preview its collapsed row shows, each tool
/// presentation once, and omits fields at their default value. Hydration
/// rebuilds the full wire shape at the decode boundary, so the generated DTOs
/// and the rest of the app never see the lite form. Mirrors web
/// `shared/api/liteTranscript.ts`.
///
/// A cut event keeps its `cursor` and `tool_input_truncated` /
/// `tool_output_truncated` flags; an expanded row fetches the full body from
/// `/event-bodies` with that cursor.
enum LiteTranscript {
    static func hydrateAnswer(_ data: Data) throws -> Data {
        guard var answer = try JSONSerialization.jsonObject(with: data) as? [String: Any] else { return data }
        let presentations = answer["tool_presentations"] as? [String: [String: Any]] ?? [:]
        answer["tool_presentations"] = [String: Any]()
        let rows = answer["rows"] as? [[String: Any]] ?? []
        answer["rows"] = rows.map { wire -> [String: Any] in
            guard var item = wire["item"] as? [String: Any] else { return wire }
            if item["session_id"] == nil { item["session_id"] = answer["session_id"] }
            if let event = item["event"] as? [String: Any] {
                item["event"] = hydrateEvent(event, itemTimestamp: item["timestamp"], presentations: presentations)
            }
            var row = wire
            row["item"] = item
            return row
        }
        return try JSONSerialization.data(withJSONObject: answer)
    }

    private static func hydrateEvent(
        _ wire: [String: Any],
        itemTimestamp: Any?,
        presentations: [String: [String: Any]]
    ) -> [String: Any] {
        var event = wire
        if event["timestamp"] == nil, let itemTimestamp {
            event["timestamp"] = itemTimestamp
        }
        let ref = event.removeValue(forKey: "tool_presentation_ref") as? String
        let presentedInput = event.removeValue(forKey: "tool_presentation_input")
        let shellSummary = event.removeValue(forKey: "tool_presentation_shell_summary")
        let children = event.removeValue(forKey: "tool_presentation_children")
        if let ref, var presentation = presentations[ref] {
            if let same = presentedInput as? String, same == "same" {
                presentation["tool_input_json"] = event["tool_input_json"] ?? NSNull()
            } else if let wrapped = presentedInput as? [String: Any] {
                presentation["tool_input_json"] = wrapped["value"] ?? NSNull()
            }
            if let shellSummary {
                presentation["shell_summary"] = shellSummary
            }
            presentation["children"] = children ?? []
            event["tool_presentation"] = presentation
        }
        return event
    }
}
