-- rig 0.47 tags a tool call's id with who issued it (`{"provider": "call_1"}`, not `"call_1"`) and
-- keeps reasoning in a shape the old blocks cannot be turned into. Rewrite the live history, so
-- conversations carry on; archived rows are only ever searched by their text.
UPDATE messages
SET content = json_set(content, '$.content', (
    SELECT json_group_array(json(
        CASE json_extract(block.value, '$.type')
            WHEN 'toolcall' THEN json_set(
                block.value, '$.id', json_object('provider', json_extract(block.value, '$.id')))
            WHEN 'toolresult' THEN json_set(
                block.value, '$.call', json_object('provider', json_extract(block.value, '$.call')))
            ELSE block.value
        END))
    FROM json_each(messages.content, '$.content') AS block
    WHERE json_extract(block.value, '$.type') != 'reasoning'
))
WHERE archived = 0 AND EXISTS (
    SELECT 1 FROM json_each(messages.content, '$.content') AS block
    WHERE block.type = 'object'
        AND json_extract(block.value, '$.type') IN ('toolcall', 'toolresult', 'reasoning')
);

-- A reply that was only reasoning has nothing left to send.
UPDATE messages SET archived = 1
WHERE archived = 0 AND role = 'assistant' AND json_array_length(content, '$.content') = 0;
