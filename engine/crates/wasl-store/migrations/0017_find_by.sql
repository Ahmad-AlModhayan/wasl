-- How the devices that share a pair find each other (`wasl_proto::FindBy` as text): automatic,
-- home_network, tailscale, or an address the person typed.
ALTER TABLE pairs ADD COLUMN find_by TEXT NOT NULL DEFAULT 'automatic';
