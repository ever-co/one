-- Assistant conversations: per person, per workspace. Messages keep the model's tool calls and
-- usage (AI is billed at cost, D18).
CREATE TABLE IF NOT EXISTS p_assistant.conversations (
    id            TEXT        PRIMARY KEY,
    account_id    TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    workspace_id  TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    title         TEXT        NOT NULL,
    -- idle | thinking | awaiting_confirmation
    state         TEXT        NOT NULL DEFAULT 'idle',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS conversations_owner
    ON p_assistant.conversations (account_id, workspace_id, updated_at DESC);

CREATE TABLE IF NOT EXISTS p_assistant.messages (
    id                 TEXT        PRIMARY KEY,
    -- Insertion order (ULIDs minted in the same millisecond do not sort by time).
    seq                BIGSERIAL   NOT NULL,
    conversation_id    TEXT        NOT NULL REFERENCES p_assistant.conversations(id) ON DELETE CASCADE,
    -- system | user | assistant | tool
    role               TEXT        NOT NULL,
    content            TEXT        NOT NULL DEFAULT '',
    tool_calls         JSONB       NOT NULL DEFAULT '[]',
    tool_call_id       TEXT,
    -- done | awaiting_confirmation | confirmed | declined | error
    status             TEXT        NOT NULL DEFAULT 'done',
    prompt_tokens      BIGINT,
    completion_tokens  BIGINT,
    cost_micro_usd     BIGINT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS messages_conversation ON p_assistant.messages (conversation_id, seq);
