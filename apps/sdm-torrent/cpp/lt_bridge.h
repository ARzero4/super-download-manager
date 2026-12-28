// Thin C++ side of the cxx bridge to libtorrent-rasterbar. Policy lives in Rust;
// this file only translates between libtorrent types and the plain structs declared
// in src/ffi.rs.
#pragma once

#include "rust/cxx.h"
#include <cstdint>
#include <map>
#include <set>
#include <memory>
#include <string>
#include <unordered_map>
#include <vector>

#include <libtorrent/session.hpp>
#include <libtorrent/torrent_handle.hpp>

namespace sdm {

struct SettingKV;
struct IpRangeFfi;
struct AddParams;
struct AddResult;
struct StatusFfi;
struct TrackerFfi;
struct PeerFfi;
struct AlertBatch;
struct CreatedFfi;
struct SessionInfoFfi;
struct StatKV;
struct PieceLayoutFfi;
struct WantedFfi;

class Session {
public:
    explicit Session(lt::session_params params);
    ~Session();

    void apply_settings(rust::Vec<SettingKV> const& settings);
    void set_lan_limited(bool limited);
    void set_ip_filter(rust::Vec<IpRangeFfi> const& blocked);
    void set_network_enabled(bool enabled);

    AddResult add_torrent(AddParams const& p);
    void remove_torrent(rust::Str id, bool delete_files);
    void pause(rust::Str id);
    void resume(rust::Str id);
    void set_file_priorities(rust::Str id, rust::Slice<const uint8_t> prios);
    void set_sequential(rust::Str id, bool on);
    void prioritize_first_last(rust::Str id);
    // Streaming: deadlines on the next `count` wanted pieces we lack, from the first one,
    // `step_ms` apart. Pieces that already have one keep it (so a late piece stays late
    // and libtorrent asks more peers for it). Returns how many deadlines were set now.
    uint32_t set_piece_deadlines(rust::Str id, uint32_t count, int32_t step_ms);
    // Drops every deadline and gives those pieces back the priority they had.
    void clear_piece_deadlines(rust::Str id);
    void add_web_seed(rust::Str id, rust::Str url);
    void add_tracker(rust::Str id, rust::Str url, uint8_t tier);
    // Returns how many were removed (matched without case or a trailing slash).
    uint32_t remove_trackers(rust::Str id, rust::Vec<rust::String> const& urls);
    void connect_peer(rust::Str id, rust::Str ip, uint16_t port);
    void force_recheck(rust::Str id);
    // The files are in `path` now (moved by the user): the torrent uses that folder from
    // now on, no file is moved. Returns once libtorrent has taken the new folder.
    void set_save_path(rust::Str id, rust::Str path);
    void flush_cache(rust::Str id);
    void force_reannounce(rust::Str id);
    void set_pex(rust::Str id, bool enabled);

    StatusFfi status(rust::Str id, bool detail) const;
    rust::Vec<TrackerFfi> trackers(rust::Str id) const;
    // Byte ranges of one file that are downloaded and checked, as [from, to) pairs
    // flattened (from0, to0, from1, to1, ...), relative to the file's start.
    rust::Vec<uint64_t> readable_ranges(rust::Str id, int32_t file) const;
    rust::Vec<PeerFfi> peers(rust::Str id) const;
    rust::Vec<rust::String> ids() const;
    bool has_torrent(rust::Str id) const;

    void post_updates();
    // Ask for resume data; returns how many requests were sent.
    uint32_t save_resume(rust::Str id, bool only_if_needed);
    uint32_t save_resume_all(bool only_if_needed);
    AlertBatch pop_alerts(uint32_t wait_ms);
    rust::Vec<uint8_t> session_state() const;
    SessionInfoFfi info() const;
    rust::Vec<StatKV> stats() const;
    rust::Vec<SettingKV> get_settings(rust::Vec<rust::String> const& names, bool defaults) const;

    // SDM's own HTTP engine fetching pieces from mirrors (docs/SPEED_PLAN.md S-1).
    PieceLayoutFfi piece_layout(rust::Str id) const;
    WantedFfi wanted_pieces(rust::Str id, uint32_t max) const;
    // Hands a whole piece to libtorrent, which hash-checks it. Returns 0 when queued (the
    // verdict comes as an A_PIECE_PASSED or A_HASH_FAILED alert), 1 when the piece isn't
    // needed (already there, or skipped), 2 while the torrent is being checked.
    uint8_t add_piece(rust::Str id, uint32_t piece, rust::Slice<const uint8_t> data);

    bool m_debug = false;

private:
    lt::torrent_handle find(rust::Str id) const;
    std::string id_of(lt::torrent_handle const& h) const;

    std::unique_ptr<lt::session> m_ses;
    std::unordered_map<std::string, lt::torrent_handle> m_by_id;
    std::unordered_map<lt::torrent_handle, std::string> m_ids;
    int64_t m_dht_nodes = 0;
    int m_dht_nodes_idx = -1;
    std::vector<int64_t> m_counters;
    // Pieces given a deadline by set_piece_deadlines() and their priority before it, by
    // torrent id.
    std::unordered_map<std::string, std::map<int, lt::download_priority_t>> m_deadlines;
    // Pieces given with add_piece() whose verdict SDM waits for: (torrent id, piece).
    std::set<std::pair<std::string, int>> m_piece_watch;
};

std::unique_ptr<Session> new_session(rust::Slice<const uint8_t> state, rust::Vec<SettingKV> const& settings);
rust::String lt_version();
CreatedFfi create_torrent(rust::Str path, int32_t piece_size, rust::Vec<rust::String> const& trackers,
                          rust::Vec<rust::String> const& web_seeds, bool is_private, rust::Str comment, bool v1_only);

} // namespace sdm
