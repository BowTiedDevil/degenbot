
CREATE TABLE IF NOT EXISTS aave_v3_continuous_cursor (
	market_id INTEGER NOT NULL,
	block_number INTEGER NOT NULL,
	block_hash VARCHAR(66) NOT NULL,
	PRIMARY KEY (market_id),
	FOREIGN KEY(market_id) REFERENCES aave_v3_markets (id) ON DELETE CASCADE,
	CHECK (block_number >= 0),
	CHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66)
);
CREATE TABLE IF NOT EXISTS aave_v3_continuous_frames (
	market_id INTEGER NOT NULL,
	block_number INTEGER NOT NULL,
	block_hash VARCHAR(66) NOT NULL,
	parent_block_number INTEGER NOT NULL,
	parent_block_hash VARCHAR(66) NOT NULL,
	PRIMARY KEY (market_id, block_hash),
	UNIQUE (market_id, block_number, block_hash),
	FOREIGN KEY(market_id) REFERENCES aave_v3_markets (id) ON DELETE CASCADE,
	CHECK (block_number > 0 AND parent_block_number = block_number - 1),
	CHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66),
	CHECK (substr(parent_block_hash, 1, 2) = '0x' AND length(parent_block_hash) = 66)
);
CREATE TABLE IF NOT EXISTS aave_v3_continuous_deltas (
	market_id INTEGER NOT NULL,
	frame_hash VARCHAR(66) NOT NULL,
	delta_sequence INTEGER NOT NULL,
	encoding_version TEXT NOT NULL,
	delta_encoding TEXT NOT NULL,
	PRIMARY KEY (market_id, frame_hash, delta_sequence),
	FOREIGN KEY(market_id) REFERENCES aave_v3_markets (id) ON DELETE CASCADE,
	FOREIGN KEY(market_id, frame_hash) REFERENCES aave_v3_continuous_frames (market_id, block_hash) ON DELETE CASCADE,
	CHECK (delta_sequence >= 0),
	CHECK (length(encoding_version) > 0),
	CHECK (length(delta_encoding) > 0),
	CHECK (substr(frame_hash, 1, 2) = '0x' AND length(frame_hash) = 66)
);
CREATE TABLE IF NOT EXISTS aave_v3_continuous_checkpoints (
	market_id INTEGER NOT NULL,
	block_number INTEGER NOT NULL,
	block_hash VARCHAR(66) NOT NULL,
	encoding_version TEXT NOT NULL,
	checkpoint_payload TEXT NOT NULL,
	PRIMARY KEY (market_id, block_hash),
	UNIQUE (market_id, block_number, block_hash),
	FOREIGN KEY(market_id) REFERENCES aave_v3_markets (id) ON DELETE CASCADE,
	CHECK (block_number >= 0),
	CHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66),
	CHECK (length(encoding_version) > 0),
	CHECK (length(checkpoint_payload) > 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_identity_sequences (
	table_name TEXT NOT NULL,
	next_id INTEGER NOT NULL,
	PRIMARY KEY (table_name),
	CHECK (length(table_name) > 0),
	CHECK (next_id >= 0)
);
CREATE TABLE IF NOT EXISTS aave_v3_identity_creations (
	market_id INTEGER NOT NULL,
	creation_order INTEGER NOT NULL,
	table_name TEXT NOT NULL,
	row_id INTEGER NOT NULL,
	row_encoding TEXT NOT NULL,
	branch_parent VARCHAR(66) NOT NULL,
	frame_hash VARCHAR(66),
	PRIMARY KEY (market_id, creation_order),
	UNIQUE (market_id, table_name, row_id),
	FOREIGN KEY(market_id) REFERENCES aave_v3_markets (id) ON DELETE CASCADE,
	CHECK (creation_order >= 0),
	CHECK (length(table_name) > 0),
	CHECK (row_id > 0),
	CHECK (length(row_encoding) > 0),
	CHECK (substr(branch_parent, 1, 2) = '0x' AND length(branch_parent) = 66),
	CHECK (frame_hash IS NULL OR (substr(frame_hash, 1, 2) = '0x' AND length(frame_hash) = 66))
);

CREATE TABLE IF NOT EXISTS pool_exchange_continuous_frames (
	exchange_id INTEGER NOT NULL,
	chain_id INTEGER NOT NULL,
	block_number INTEGER NOT NULL,
	block_hash VARCHAR(66) NOT NULL,
	parent_block_hash VARCHAR(66) NOT NULL,
	PRIMARY KEY (exchange_id, block_hash),
	UNIQUE (exchange_id, block_number, block_hash),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id) ON DELETE CASCADE,
	CHECK (block_number > 0),
	CHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66),
	CHECK (substr(parent_block_hash, 1, 2) = '0x' AND length(parent_block_hash) = 66)
);
CREATE TABLE IF NOT EXISTS pool_exchange_continuous_deltas (
	exchange_id INTEGER NOT NULL,
	frame_hash VARCHAR(66) NOT NULL,
	delta_sequence INTEGER NOT NULL,
	encoding_version TEXT NOT NULL,
	delta_encoding TEXT NOT NULL,
	PRIMARY KEY (exchange_id, frame_hash, delta_sequence),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id) ON DELETE CASCADE,
	FOREIGN KEY(exchange_id, frame_hash) REFERENCES pool_exchange_continuous_frames (exchange_id, block_hash) ON DELETE CASCADE,
	CHECK (delta_sequence >= 0),
	CHECK (length(encoding_version) > 0),
	CHECK (length(delta_encoding) > 0),
	CHECK (substr(frame_hash, 1, 2) = '0x' AND length(frame_hash) = 66)
);
CREATE TABLE IF NOT EXISTS pool_exchange_continuous_checkpoints (
	exchange_id INTEGER NOT NULL,
	block_number INTEGER NOT NULL,
	block_hash VARCHAR(66) NOT NULL,
	encoding_version TEXT NOT NULL,
	checkpoint_payload TEXT NOT NULL,
	PRIMARY KEY (exchange_id, block_hash),
	UNIQUE (exchange_id, block_number, block_hash),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id) ON DELETE CASCADE,
	CHECK (block_number >= 0),
	CHECK (length(encoding_version) > 0),
	CHECK (length(checkpoint_payload) > 0),
	CHECK (substr(block_hash, 1, 2) = '0x' AND length(block_hash) = 66)
);
