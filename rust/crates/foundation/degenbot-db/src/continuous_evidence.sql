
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
