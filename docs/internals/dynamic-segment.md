# The dynamic segment is retired

Row values are now one merged acc document per entry: declared fields and open fields live in the same document, decoded through a single read path (`Collection::fetch`, ADR-0093). There is no slot `0x01`, no block-table value area, and no `parts::Value` half-door. See [ADR-0093](../adr/0093-value-encoding-v2-merged-acc-document.md) and [MODELING: dynamic fields](../MODELING.md#dynamic-fields-and-the-merged-document-adr-0093).

