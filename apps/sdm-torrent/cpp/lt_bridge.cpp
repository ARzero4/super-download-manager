// Thin C++ side of the cxx bridge to libtorrent-rasterbar 2.1.
//
// Errors are thrown as std::exception; cxx turns them into Rust `Err`s.
// Files are reported without pad files (BEP 47), so file indexes seen by Rust are
// indexes into the list of real files.

#include "sdm-torrent-sidecar/cpp/lt_bridge.h"
#include "sdm-torrent-sidecar/src/ffi.rs.h"

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/announce_entry.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/disabled_disk_io.hpp>
#include <libtorrent/hex.hpp>
#include <libtorrent/ip_filter.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/mmap_disk_io.hpp>
#include <libtorrent/peer_info.hpp>
#include <libtorrent/posix_disk_io.hpp>
#include <libtorrent/pread_disk_io.hpp>
#include <libtorrent/read_resume_data.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/session_stats.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/version.hpp>
#include <libtorrent/write_resume_data.hpp>

#include <algorithm>
#include <cctype>
#include <chrono>
#include <thread>
#include <climits>
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <stdexcept>
#include <vector>

namespace sdm {

namespace {

// Alert kinds; keep in sync with ALERT_* in src/session.rs.
enum : uint8_t {
    A_ADDED = 1,
    A_ADD_FAILED = 2,
    A_METADATA = 3,
    A_STATE = 4,
    A_FINISHED = 5,
    A_RESUME_DATA = 6,
    A_RESUME_FAILED = 7,
    A_REMOVED = 8,
    A_DELETED = 9,
    A_TORRENT_ERROR = 10,
    A_FILE_ERROR = 11,
    A_HASH_FAILED = 12,
    A_LISTEN_OK = 13,
    A_LISTEN_FAILED = 14,
    A_PORTMAP = 15,
    A_PORTMAP_FAILED = 16,
    A_CHECKED = 18,
    A_TRACKER_ERROR = 19,
    A_DELETE_FAILED = 20,
    A_FLUSHED = 21,
    A_PIECE_PASSED = 22,
};

std::string to_std(rust::Str s) { return std::string(s.data(), s.size()); }

// Strings from libtorrent and Windows (error messages in the ANSI code page, Latin-1
// magnet names, peer client names, tracker messages) are not always UTF-8, and
// rust::String(std::string) throws on invalid UTF-8; these replace bad bytes instead.
rust::String lstr(std::string const& s) { return rust::String::lossy(s); }
rust::String lstr(char const* s) { return rust::String::lossy(s ? s : ""); }

rust::String hex_id(lt::info_hash_t const& ih) {
    auto const best = ih.get_best();
    return lstr(lt::aux::to_hex(best));
}

std::string id_string(lt::info_hash_t const& ih) {
    return lt::aux::to_hex(ih.get_best());
}

std::string tracker_key(std::string u) {
    while (!u.empty() && (u.back() == '/' || u.back() == ' ')) u.pop_back();
    for (auto& c : u) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return u;
}

// The same torrent added again (like qBittorrent): its trackers and web seeds that the
// torrent already here lacks join it, in new tiers after the existing ones. Not for
// private torrents (BEP 27: their trackers are the tracker's to choose). Returns the
// number of trackers added.
int merge_sources(lt::torrent_handle const& h, lt::add_torrent_params const& atp) {
    auto const ti = h.torrent_file();
    if (!h.is_valid() || (ti && ti->priv()) || (atp.ti && atp.ti->priv())) return 0;
    auto const have = h.trackers();
    int tier = 0;
    for (auto const& t : have) tier = std::max(tier, int(t.tier) + 1);
    int added = 0;
    for (auto const& u : atp.trackers) {
        auto const key = tracker_key(u);
        bool const known = std::any_of(have.begin(), have.end(), [&](lt::announce_entry const& t) { return tracker_key(t.url) == key; });
        if (known || key.empty()) continue;
        lt::announce_entry ae(u);
        ae.tier = static_cast<std::uint8_t>(std::min(tier++, 255));
        h.add_tracker(ae);
        ++added;
    }
    for (auto const& u : atp.url_seeds) h.add_url_seed(u);
    if (added > 0) h.force_reannounce();
    return added;
}

[[noreturn]] void duplicate_of(std::string const& id, int added) {
    throw std::runtime_error("duplicate: torrent already added: id=" + id + " new_trackers=" + std::to_string(added));
}

lt::settings_pack to_pack(rust::Vec<SettingKV> const& settings) {
    lt::settings_pack p;
    for (auto const& kv : settings) {
        std::string const name(kv.name.data(), kv.name.size());
        int const idx = lt::setting_by_name(name);
        if (idx < 0) throw std::invalid_argument("unknown libtorrent setting: " + name);
        switch (kv.kind) {
        case 0: p.set_int(idx, static_cast<int>(kv.int_value)); break;
        case 1: p.set_bool(idx, kv.int_value != 0); break;
        case 2: p.set_str(idx, std::string(kv.str_value.data(), kv.str_value.size())); break;
        default: throw std::invalid_argument("bad setting kind for " + name);
        }
    }
    return p;
}

std::vector<lt::file_index_t> real_files(lt::file_storage const& fs) {
    std::vector<lt::file_index_t> out;
    for (auto const f : fs.file_range())
        if (!fs.pad_file_at(f)) out.push_back(f);
    return out;
}

rust::Vec<FileEntryFfi> file_entries(lt::torrent_info const& ti) {
    rust::Vec<FileEntryFfi> out;
    auto const& fs = ti.layout();
    for (auto const f : real_files(fs)) {
        std::string p = fs.file_path(f);
        for (auto& c : p) if (c == '\\') c = '/';
        out.push_back(FileEntryFfi{lstr(p), fs.file_size(f)});
    }
    return out;
}

lt::download_priority_t prio_from(uint8_t v) {
    switch (v) {
    case 0: return lt::dont_download;
    case 1: return lt::low_priority;
    case 3: return lt::top_priority;
    default: return lt::default_priority;
    }
}

uint8_t prio_to(lt::download_priority_t p) {
    if (p == lt::dont_download) return 0;
    if (p < lt::default_priority) return 1;
    if (p > lt::default_priority) return 3;
    return 2;
}

uint8_t state_code(lt::torrent_status::state_t s) {
    switch (s) {
    case lt::torrent_status::checking_resume_data: return 0;
    case lt::torrent_status::checking_files: return 1;
    case lt::torrent_status::downloading_metadata: return 2;
    case lt::torrent_status::downloading: return 3;
    case lt::torrent_status::finished: return 4;
    case lt::torrent_status::seeding: return 5;
    default: return 3;
    }
}

lt::tcp::endpoint parse_endpoint(std::string const& s) {
    auto const colon = s.rfind(':');
    if (colon == std::string::npos) throw std::invalid_argument("peer address without port: " + s);
    std::string host = s.substr(0, colon);
    if (host.size() >= 2 && host.front() == '[' && host.back() == ']') host = host.substr(1, host.size() - 2);
    lt::error_code ec;
    auto const addr = lt::make_address(host, ec);
    if (ec) throw std::invalid_argument("bad peer address: " + s);
    return lt::tcp::endpoint(addr, static_cast<std::uint16_t>(std::stoi(s.substr(colon + 1))));
}

AlertFfi make_alert(uint8_t kind, std::string id, std::string msg, int64_t num = 0) {
    return AlertFfi{kind, lstr(id), lstr(msg), num, rust::Vec<uint8_t>()};
}

} // namespace

Session::Session(lt::session_params params)
    : m_ses(std::make_unique<lt::session>(std::move(params))) {
    m_dht_nodes_idx = lt::find_metric_idx("dht.dht_nodes");
    // Wake the engine's loop when alerts wait (called on libtorrent's network thread,
    // with its alert lock held: alerts_waiting() only posts to a channel).
    m_ses->set_alert_notify([] { alerts_waiting(); });
}

Session::~Session() = default;

lt::torrent_handle Session::find(rust::Str id) const {
    auto const it = m_by_id.find(to_std(id));
    if (it == m_by_id.end() || !it->second.is_valid()) throw std::out_of_range("not_found: no such torrent");
    return it->second;
}

std::string Session::id_of(lt::torrent_handle const& h) const {
    auto const it = m_ids.find(h);
    if (it != m_ids.end()) return it->second;
    return id_string(h.info_hashes());
}

void Session::apply_settings(rust::Vec<SettingKV> const& settings) {
    m_ses->apply_settings(to_pack(settings));
}

void Session::set_lan_limited(bool limited) {
    // libtorrent puts LAN/loopback peers in an unlimited "local" class by default.
    // To apply the global limits to them too, map every address to the global class.
    lt::ip_filter f;
    std::uint32_t const g = 1u << static_cast<std::uint32_t>(lt::session::global_peer_class_id);
    std::uint32_t const l = 1u << static_cast<std::uint32_t>(lt::session::local_peer_class_id);
    f.add_rule(lt::make_address("0.0.0.0"), lt::make_address("255.255.255.255"), g);
    f.add_rule(lt::make_address("::"), lt::make_address("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"), g);
    if (!limited) {
        char const* v4[][2] = {{"10.0.0.0", "10.255.255.255"}, {"172.16.0.0", "172.31.255.255"},
                               {"192.168.0.0", "192.168.255.255"}, {"169.254.0.0", "169.254.255.255"},
                               {"127.0.0.0", "127.255.255.255"}};
        for (auto const& r : v4) f.add_rule(lt::make_address(r[0]), lt::make_address(r[1]), l);
        char const* v6[][2] = {{"fc00::", "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"},
                               {"fe80::", "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff"}, {"::1", "::1"}};
        for (auto const& r : v6) f.add_rule(lt::make_address(r[0]), lt::make_address(r[1]), l);
    }
    m_ses->set_peer_class_filter(f);
}

void Session::set_ip_filter(rust::Vec<IpRangeFfi> const& blocked) {
    lt::ip_filter f;
    for (auto const& r : blocked) {
        lt::error_code ec1, ec2;
        auto const a = lt::make_address(std::string(r.first.data(), r.first.size()), ec1);
        auto const b = lt::make_address(std::string(r.last.data(), r.last.size()), ec2);
        if (ec1 || ec2 || a.is_v4() != b.is_v4()) continue;
        f.add_rule(a, b, lt::ip_filter::blocked);
    }
    m_ses->set_ip_filter(f);
}

void Session::set_network_enabled(bool enabled) {
    if (enabled) m_ses->resume();
    else m_ses->pause();
}

AddResult Session::add_torrent(AddParams const& p) {
    lt::add_torrent_params atp;
    lt::error_code ec;
    if (!p.resume.empty()) {
        atp = lt::read_resume_data({reinterpret_cast<char const*>(p.resume.data()), static_cast<std::ptrdiff_t>(p.resume.size())}, ec);
        if (ec) throw std::runtime_error("invalid_torrent: bad resume data: " + ec.message());
    } else if (!p.torrent.empty()) {
        atp = lt::load_torrent_buffer({reinterpret_cast<char const*>(p.torrent.data()), static_cast<std::ptrdiff_t>(p.torrent.size())}, ec, lt::load_torrent_limits{});
        if (ec) throw std::runtime_error("invalid_torrent: " + ec.message());
    } else {
        atp = lt::parse_magnet_uri(std::string(p.magnet.data(), p.magnet.size()), ec);
        if (ec) throw std::runtime_error("invalid_torrent: bad magnet link: " + ec.message());
    }

    if (p.resume.empty()) {
        atp.save_path = std::string(p.save_path.data(), p.save_path.size());
        // SDM runs its own queues, so libtorrent's auto-management stays off.
        atp.flags &= ~lt::torrent_flags::auto_managed;
        atp.flags &= ~lt::torrent_flags::paused;
        if (p.paused) atp.flags |= lt::torrent_flags::paused;
        if (p.sequential) atp.flags |= lt::torrent_flags::sequential_download;
        if (p.disable_pex) atp.flags |= lt::torrent_flags::disable_pex;
        atp.flags |= lt::torrent_flags::duplicate_is_error;
        if (!p.file_priorities.empty() && atp.ti) {
            auto const files = real_files(atp.ti->layout());
            atp.file_priorities.assign(atp.ti->layout().num_files(), lt::default_priority);
            for (std::size_t i = 0; i < files.size() && i < p.file_priorities.size(); ++i)
                atp.file_priorities[static_cast<int>(files[i])] = prio_from(p.file_priorities[i]);
        }
    } else {
        atp.flags &= ~lt::torrent_flags::auto_managed;
    }
    for (auto const& u : p.web_seeds) atp.url_seeds.emplace_back(u.data(), u.size());
    std::vector<lt::tcp::endpoint> peers;
    for (auto const& peer : p.peers) peers.push_back(parse_endpoint(std::string(peer.data(), peer.size())));

    std::string id = p.id.empty() ? id_string(atp.ti ? atp.ti->info_hashes() : atp.info_hashes)
                                  : std::string(p.id.data(), p.id.size());
    if (auto const it = m_by_id.find(id); it != m_by_id.end()) duplicate_of(id, merge_sources(it->second, atp));
    // The same torrent under its other hash (a hybrid v1+v2 torrent added once by each).
    auto const ih = atp.ti ? atp.ti->info_hashes() : atp.info_hashes;
    for (auto const& [hid, have] : m_by_id) {
        auto const hih = have.info_hashes();
        if ((ih.has_v1() && hih.has_v1() && ih.v1 == hih.v1) || (ih.has_v2() && hih.has_v2() && ih.v2 == hih.v2))
            duplicate_of(hid, merge_sources(have, atp));
    }

    lt::torrent_handle h = m_ses->add_torrent(std::move(atp), ec);
    if (ec) {
        if (ec == lt::errors::duplicate_torrent) throw std::runtime_error("duplicate: torrent already added");
        throw std::runtime_error("io: " + ec.message());
    }
    m_by_id[id] = h;
    m_ids[h] = id;
    // connect_peer() marks the peers as supporting encryption and uTP, so with
    // encryption "prefer" the first attempt is encrypted (peers in atp.peers would be
    // tried in plain text first).
    for (auto const& ep : peers) h.connect_peer(ep);

    AddResult r;
    r.id = lstr(id);
    auto const st = h.status(lt::torrent_handle::query_name);
    r.name = lstr(st.name);
    auto const ti = h.torrent_file();
    r.has_metadata = bool(ti);
    r.is_private = ti ? ti->priv() : false;
    if (ti) r.files = file_entries(*ti);
    return r;
}

void Session::remove_torrent(rust::Str id, bool delete_files) {
    auto const h = find(id);
    m_ses->remove_torrent(h, delete_files ? lt::session_handle::delete_files : lt::remove_flags_t{});
    m_by_id.erase(to_std(id));
    m_ids.erase(h);
    m_deadlines.erase(to_std(id));
    std::string const sid = to_std(id);
    for (auto it = m_piece_watch.lower_bound({sid, INT_MIN}); it != m_piece_watch.end() && it->first == sid;) it = m_piece_watch.erase(it);
}

void Session::pause(rust::Str id) {
    auto const h = find(id);
    h.unset_flags(lt::torrent_flags::auto_managed);
    h.pause(lt::torrent_handle::graceful_pause);
}

void Session::resume(rust::Str id) {
    auto const h = find(id);
    h.unset_flags(lt::torrent_flags::auto_managed);
    h.resume();
}

void Session::set_file_priorities(rust::Str id, rust::Slice<const uint8_t> prios) {
    auto const h = find(id);
    auto const ti = h.torrent_file();
    if (!ti) throw std::runtime_error("invalid_argument: metadata not received yet");
    auto const files = real_files(ti->layout());
    auto v = h.get_file_priorities();
    v.resize(ti->layout().num_files(), lt::default_priority);
    for (std::size_t i = 0; i < files.size() && i < prios.size(); ++i) v[static_cast<int>(files[i])] = prio_from(prios[i]);
    h.prioritize_files(v);
}

void Session::set_sequential(rust::Str id, bool on) {
    auto const h = find(id);
    if (on) h.set_flags(lt::torrent_flags::sequential_download);
    else h.unset_flags(lt::torrent_flags::sequential_download);
}

void Session::prioritize_first_last(rust::Str id) {
    auto const h = find(id);
    auto const ti = h.torrent_file();
    if (!ti) return;
    auto const& fs = ti->layout();
    auto const fprio = h.get_file_priorities();
    for (auto const f : real_files(fs)) {
        if (fs.file_size(f) == 0) continue;
        if (static_cast<int>(f) < static_cast<int>(fprio.size()) && fprio[static_cast<int>(f)] == lt::dont_download) continue;
        auto const first = fs.map_file(f, 0, 1).piece;
        auto const last = fs.map_file(f, fs.file_size(f) - 1, 1).piece;
        h.piece_priority(first, lt::top_priority);
        h.piece_priority(last, lt::top_priority);
    }
}

uint32_t Session::set_piece_deadlines(rust::Str id, uint32_t count, int32_t step_ms) {
    auto const h = find(id);
    if (!h.torrent_file()) return 0;
    auto const st = h.status(lt::torrent_handle::query_pieces);
    if (st.is_seeding || st.is_finished) return 0;
    auto const have = [&](int p) { return p < static_cast<int>(st.pieces.size()) && st.pieces.get_bit(lt::piece_index_t{p}); };
    // set_piece_deadline() raises a skipped piece to top priority: skipped ones are left out.
    auto const prios = h.get_piece_priorities();
    auto const skipped = [&](int p) {
        return p >= static_cast<int>(prios.size()) || prios[static_cast<std::size_t>(p)] == lt::dont_download;
    };
    auto& given = m_deadlines[to_std(id)];
    // Downloaded, or skipped since (libtorrent dropped its deadline then): forget it.
    for (auto it = given.begin(); it != given.end();) it = have(it->first) || skipped(it->first) ? given.erase(it) : std::next(it);
    std::vector<std::pair<lt::piece_index_t, lt::download_priority_t>> back;
    uint32_t pos = 0;
    for (int p = 0; p < static_cast<int>(prios.size()) && pos < count; ++p) {
        if (have(p) || skipped(p)) continue;
        ++pos;
        auto const prio = prios[static_cast<std::size_t>(p)];
        if (!given.emplace(p, prio).second) continue;
        h.set_piece_deadline(lt::piece_index_t{p}, static_cast<int>(pos) * step_ms);
        back.emplace_back(lt::piece_index_t{p}, prio);
    }
    // set_piece_deadline() also raises the piece to top priority, and with sequential
    // download on the piece picker takes top-priority pieces first in no particular order
    // (piece_picker::pick_pieces), so pieces arrived with holes. The deadline stays with
    // the old priority: deadline requests go in deadline order, the rest from the cursor.
    if (!back.empty()) h.prioritize_pieces(back);
    return static_cast<uint32_t>(back.size());
}

void Session::clear_piece_deadlines(rust::Str id) {
    auto const h = find(id);
    h.clear_piece_deadlines();
    // clear_piece_deadlines() leaves the pieces it drops at low priority: give them back
    // what they had (not via the file priorities, which may have a change in flight).
    auto const it = m_deadlines.find(to_std(id));
    if (it == m_deadlines.end()) return;
    std::vector<std::pair<lt::piece_index_t, lt::download_priority_t>> back;
    for (auto const& [p, prio] : it->second) back.emplace_back(lt::piece_index_t{p}, prio);
    m_deadlines.erase(it);
    if (!back.empty()) h.prioritize_pieces(back);
}

void Session::add_web_seed(rust::Str id, rust::Str url) { find(id).add_url_seed(to_std(url)); }

void Session::add_tracker(rust::Str id, rust::Str url, uint8_t tier) {
    lt::announce_entry ae(to_std(url));
    ae.tier = tier;
    find(id).add_tracker(ae);
}

uint32_t Session::remove_trackers(rust::Str id, rust::Vec<rust::String> const& urls) {
    auto const h = find(id);
    std::vector<std::string> drop;
    for (auto const& u : urls) drop.push_back(tracker_key(std::string(u.data(), u.size())));
    auto v = h.trackers();
    auto const before = v.size();
    v.erase(std::remove_if(v.begin(), v.end(), [&](lt::announce_entry const& ae) {
        return std::find(drop.begin(), drop.end(), tracker_key(ae.url)) != drop.end();
    }), v.end());
    if (v.size() != before) h.replace_trackers(v);
    return static_cast<uint32_t>(before - v.size());
}

void Session::connect_peer(rust::Str id, rust::Str ip, uint16_t port) {
    lt::error_code ec;
    auto const addr = lt::make_address(to_std(ip), ec);
    if (ec) throw std::invalid_argument("invalid_argument: bad peer address");
    find(id).connect_peer(lt::tcp::endpoint(addr, port));
}

void Session::force_recheck(rust::Str id) { find(id).force_recheck(); }

void Session::set_save_path(rust::Str id, rust::Str path) {
    auto const h = find(id);
    h.move_storage(to_std(path), lt::move_flags_t::reset_save_path);
    // The disk thread takes the new folder; wait for it (a few ms) so a recheck that
    // follows reads the files there.
    for (int i = 0; i < 500; ++i) {
        if (!h.status(lt::torrent_handle::query_save_path).moving_storage) return;
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
}
void Session::flush_cache(rust::Str id) { find(id).flush_cache(); }
void Session::force_reannounce(rust::Str id) { find(id).force_reannounce(); }

void Session::set_pex(rust::Str id, bool enabled) {
    auto const h = find(id);
    if (enabled) h.unset_flags(lt::torrent_flags::disable_pex);
    else h.set_flags(lt::torrent_flags::disable_pex);
}

namespace {
StatusFfi convert_status(lt::torrent_status const& st, std::string const& id) {
    StatusFfi s{};
    s.id = lstr(id);
    s.name = lstr(st.name);
    s.state = state_code(st.state);
    s.paused = bool(st.flags & lt::torrent_flags::paused);
    s.has_metadata = st.has_metadata;
    auto const ti = st.torrent_file.lock();
    s.is_private = ti ? ti->priv() : false;
    s.piece_length = ti ? ti->piece_length() : 0;
    s.save_path = lstr(st.save_path);
    s.progress = st.progress;
    s.total_wanted = st.total_wanted;
    s.total_wanted_done = st.total_wanted_done;
    s.all_time_download = st.all_time_download;
    s.all_time_upload = st.all_time_upload;
    s.download_rate = st.download_payload_rate;
    s.upload_rate = st.upload_payload_rate;
    s.peers = st.num_peers;
    s.seeds = st.num_seeds;
    s.swarm_seeds = st.num_complete;
    s.swarm_peers = st.num_incomplete;
    s.connect_candidates = st.connect_candidates;
    s.seeding_secs = st.finished_duration.count();
    s.active_secs = st.active_duration.count();
    s.sequential = bool(st.flags & lt::torrent_flags::sequential_download);
    s.has_incoming = st.has_incoming;
    s.is_finished = st.is_finished;
    s.is_seeding = st.is_seeding;
    if (st.errc) s.error = lstr(st.errc.message());
    return s;
}
} // namespace

StatusFfi Session::status(rust::Str id, bool detail) const {
    auto const h = find(id);
    auto const st = h.status(lt::torrent_handle::query_name | lt::torrent_handle::query_save_path
                             | lt::torrent_handle::query_torrent_file);
    StatusFfi s = convert_status(st, to_std(id));
    if (detail) {
        if (auto const ti = h.torrent_file()) {
            auto const& fs = ti->layout();
            auto const progress = h.file_progress();
            auto const prios = h.get_file_priorities();
            for (auto const f : real_files(fs)) {
                int const i = static_cast<int>(f);
                std::string p = fs.file_path(f);
                for (auto& c : p) if (c == '\\') c = '/';
                s.files.push_back(FileStatusFfi{lstr(p), fs.file_size(f),
                                                i < static_cast<int>(progress.size()) ? progress[i] : 0,
                                                i < static_cast<int>(prios.size()) ? prio_to(prios[i]) : uint8_t(2)});
            }
        }
        for (auto const& u : h.url_seeds()) s.web_seeds.push_back(lstr(u));
    }
    return s;
}

rust::Vec<uint64_t> Session::readable_ranges(rust::Str id, int32_t file) const {
    rust::Vec<uint64_t> out;
    auto h = find(id);
    auto ti = h.torrent_file();
    if (!ti) return out;
    auto const& fs = ti->layout();
    // `file` counts the files SDM lists: padding files left out, as in status().
    auto const real = real_files(fs);
    if (file < 0 || file >= static_cast<int>(real.size())) throw std::runtime_error("no such file in this torrent");
    lt::file_index_t const fi = real[static_cast<std::size_t>(file)];
    std::int64_t const start = fs.file_offset(fi);
    std::int64_t const size = fs.file_size(fi);
    if (size <= 0) return out;
    lt::torrent_status const st = h.status(lt::torrent_handle::query_pieces);
    // A seed may leave its piece map empty: it has everything.
    if (st.is_seeding || (st.pieces.empty() && st.state == lt::torrent_status::seeding)) {
        out.push_back(0);
        out.push_back(std::uint64_t(size));
        return out;
    }
    std::int64_t const plen = fs.piece_length();
    int const first = static_cast<int>(start / plen);
    int const last = static_cast<int>((start + size - 1) / plen);
    std::int64_t run_from = -1, run_to = -1;
    for (int p = first; p <= last; ++p) {
        lt::piece_index_t const pi{p};
        bool const have = static_cast<int>(st.pieces.size()) > p && st.pieces.get_bit(pi);
        std::int64_t const a = std::max<std::int64_t>(std::int64_t(p) * plen, start) - start;
        std::int64_t const b = std::min<std::int64_t>(std::int64_t(p) * plen + fs.piece_size(pi), start + size) - start;
        if (have) {
            if (run_from < 0) run_from = a;
            run_to = b;
        } else if (run_from >= 0) {
            out.push_back(std::uint64_t(run_from));
            out.push_back(std::uint64_t(run_to));
            run_from = -1;
        }
    }
    if (run_from >= 0) {
        out.push_back(std::uint64_t(run_from));
        out.push_back(std::uint64_t(run_to));
    }
    return out;
}

// Why a tracker fails, by error code (messages are translated by Windows). Keep in sync
// with TrackerProblem in crates/sdm-torrent/src/types.rs.
enum : uint8_t { P_NONE = 0, P_GONE = 1, P_PARKED = 2, P_NO_ANSWER = 3, P_REFUSED = 4, P_NOT_TRACKER = 5, P_OTHER = 6 };

uint8_t tracker_problem(lt::error_code const& ec) {
    if (!ec) return P_NONE;
    auto const& cat = ec.category();
    int const v = ec.value();
    if (cat == lt::http_category()) {
        // 403, 404, 410: the address isn't (or no longer is) a tracker that takes us.
        if (v == 403 || v == 404 || v == 410) return P_REFUSED;
        return v >= 500 ? P_NO_ANSWER : P_OTHER;
    }
    if (cat == lt::bdecode_category()) return P_NOT_TRACKER;
    if (cat == lt::libtorrent_category()) {
        if (v == lt::errors::timed_out) return P_NO_ANSWER;
        if (v == lt::errors::invalid_tracker_response || v == lt::errors::invalid_tracker_response_length) return P_NOT_TRACKER;
        if (v == lt::errors::ssrf_mitigation) return P_PARKED;
        return P_OTHER;
    }
    // Sockets and name lookup (Winsock codes on Windows, errno elsewhere).
    if (ec == boost::asio::error::host_not_found || ec == boost::asio::error::no_data
        || ec == boost::asio::error::host_not_found_try_again) return P_GONE;
#ifdef _WIN32
    if (v == 11001 || v == 11004) return P_GONE;      // WSAHOST_NOT_FOUND, WSANO_DATA
    if (v == 10049) return P_PARKED;                  // WSAEADDRNOTAVAIL: resolves to 0.0.0.0 or similar
    if (v == 10060 || v == 10061 || v == 10065 || v == 10051) return P_NO_ANSWER; // timed out, refused, unreachable
#endif
    if (ec == boost::system::errc::address_not_available) return P_PARKED;
    if (ec == boost::asio::error::timed_out || ec == boost::asio::error::connection_refused
        || ec == boost::asio::error::host_unreachable || ec == boost::asio::error::network_unreachable) return P_NO_ANSWER;
    return P_OTHER;
}

rust::Vec<TrackerFfi> Session::trackers(rust::Str id) const {
    rust::Vec<TrackerFfi> out;
    for (auto const& ae : find(id).trackers()) {
        TrackerFfi t{};
        t.url = lstr(ae.url);
        t.tier = ae.tier;
        t.seeds = -1;
        t.peers = -1;
        bool any_working = false, any_updating = false;
        uint32_t fails = 0;
        std::string msg;
        uint8_t problem = P_NONE;
        for (auto const& ep : ae.endpoints) {
            for (auto const& ih : ep.info_hashes) {
                if (ih.updating) any_updating = true;
                if (ih.start_sent && ih.fails == 0) any_working = true;
                fails = std::max<uint32_t>(fails, ih.fails);
                if (ih.last_error && problem == P_NONE) problem = tracker_problem(ih.last_error);
                if (ih.last_error && msg.empty()) msg = ih.last_error.message();
                else if (!ih.message.empty() && msg.empty()) msg = ih.message;
                if (ih.scrape_complete >= 0) t.seeds = std::max(t.seeds, ih.scrape_complete);
                if (ih.scrape_incomplete >= 0) t.peers = std::max(t.peers, ih.scrape_incomplete);
            }
        }
        t.working = any_working;
        t.updating = any_updating;
        t.fails = fails;
        t.message = lstr(msg);
        t.problem = any_working ? P_NONE : problem;
        out.push_back(std::move(t));
    }
    return out;
}

rust::Vec<PeerFfi> Session::peers(rust::Str id) const {
    std::vector<lt::peer_info> v;
    find(id).get_peer_info(v);
    rust::Vec<PeerFfi> out;
    for (auto const& p : v) {
        PeerFfi f{};
        auto const ep = p.remote_endpoint();
        f.addr = lstr(ep.address().to_string() + ":" + std::to_string(ep.port()));
        f.client = lstr(p.client);
        f.utp = bool(p.flags & lt::peer_info::utp_socket);
        f.encrypted = bool(p.flags & (lt::peer_info::rc4_encrypted | lt::peer_info::plaintext_encrypted));
        f.incoming = !(p.flags & lt::peer_info::outgoing_connection);
        f.seed = bool(p.flags & lt::peer_info::seed);
        f.web_seed = p.connection_type != lt::peer_info::standard_bittorrent;
        f.waiting_disk = bool(p.write_state & lt::peer_info::bw_disk) || bool(p.read_state & lt::peer_info::bw_disk);
        f.choked_us = bool(p.flags & lt::peer_info::interesting) && bool(p.flags & lt::peer_info::choked);
        f.download_rate = p.payload_down_speed;
        f.upload_rate = p.payload_up_speed;
        f.progress = p.progress;
        out.push_back(std::move(f));
    }
    return out;
}

rust::Vec<rust::String> Session::ids() const {
    rust::Vec<rust::String> out;
    for (auto const& kv : m_by_id) out.push_back(lstr(kv.first));
    return out;
}

bool Session::has_torrent(rust::Str id) const { return m_by_id.count(to_std(id)) != 0; }

void Session::post_updates() {
    m_ses->post_torrent_updates(lt::torrent_handle::query_name | lt::torrent_handle::query_save_path
                                | lt::torrent_handle::query_torrent_file);
    m_ses->post_session_stats();
}

uint32_t Session::save_resume(rust::Str id, bool only_if_needed) {
    auto const h = find(id);
    if (only_if_needed && !h.need_save_resume_data()) return 0;
    h.save_resume_data(lt::torrent_handle::save_info_dict);
    return 1;
}

uint32_t Session::save_resume_all(bool only_if_needed) {
    uint32_t n = 0;
    for (auto const& kv : m_by_id) {
        auto const& h = kv.second;
        if (!h.is_valid()) continue;
        if (only_if_needed && !h.need_save_resume_data()) continue;
        h.save_resume_data(lt::torrent_handle::save_info_dict);
        ++n;
    }
    return n;
}

AlertBatch Session::pop_alerts(uint32_t wait_ms) {
    AlertBatch b;
    if (wait_ms > 0) m_ses->wait_for_alert(std::chrono::milliseconds(wait_ms));
    std::vector<lt::alert*> alerts;
    m_ses->pop_alerts(&alerts);
    for (lt::alert* a : alerts) {
        // One alert that fails to convert must not lose the others in the batch
        // (resume data, finished, ...).
        try {
        if (m_debug && !lt::alert_cast<lt::state_update_alert>(a) && !lt::alert_cast<lt::session_stats_alert>(a))
            std::fprintf(stderr, "[lt] %s: %s\n", a->what(), a->message().c_str());
        if (auto const* x = lt::alert_cast<lt::state_update_alert>(a)) {
            for (auto const& st : x->status) {
                auto const it = m_ids.find(st.handle);
                if (it == m_ids.end()) continue;
                b.updates.push_back(convert_status(st, it->second));
            }
        } else if (auto const* x = lt::alert_cast<lt::session_stats_alert>(a)) {
            auto const c = x->counters();
            if (m_dht_nodes_idx >= 0 && m_dht_nodes_idx < static_cast<int>(c.size())) m_dht_nodes = c[m_dht_nodes_idx];
            m_counters.assign(c.begin(), c.end());
        } else if (auto const* x = lt::alert_cast<lt::save_resume_data_alert>(a)) {
            auto const buf = lt::write_resume_data_buf(x->params);
            AlertFfi f = make_alert(A_RESUME_DATA, id_of(x->handle), "");
            f.data.reserve(buf.size());
            for (char c : buf) f.data.push_back(static_cast<uint8_t>(c));
            b.alerts.push_back(std::move(f));
        } else if (auto const* x = lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
            b.alerts.push_back(make_alert(A_RESUME_FAILED, id_of(x->handle), x->error.message()));
        } else if (auto const* x = lt::alert_cast<lt::metadata_received_alert>(a)) {
            b.alerts.push_back(make_alert(A_METADATA, id_of(x->handle), ""));
        } else if (auto const* x = lt::alert_cast<lt::state_changed_alert>(a)) {
            b.alerts.push_back(make_alert(A_STATE, id_of(x->handle), "", state_code(x->state)));
        } else if (auto const* x = lt::alert_cast<lt::torrent_finished_alert>(a)) {
            b.alerts.push_back(make_alert(A_FINISHED, id_of(x->handle), ""));
        } else if (auto const* x = lt::alert_cast<lt::cache_flushed_alert>(a)) {
            b.alerts.push_back(make_alert(A_FLUSHED, id_of(x->handle), ""));
        } else if (auto const* x = lt::alert_cast<lt::torrent_checked_alert>(a)) {
            b.alerts.push_back(make_alert(A_CHECKED, id_of(x->handle), ""));
        } else if (auto const* x = lt::alert_cast<lt::torrent_removed_alert>(a)) {
            b.alerts.push_back(make_alert(A_REMOVED, id_string(x->info_hashes), ""));
        } else if (auto const* x = lt::alert_cast<lt::torrent_deleted_alert>(a)) {
            b.alerts.push_back(make_alert(A_DELETED, id_string(x->info_hashes), ""));
        } else if (auto const* x = lt::alert_cast<lt::torrent_delete_failed_alert>(a)) {
            b.alerts.push_back(make_alert(A_DELETE_FAILED, id_string(x->info_hashes), x->error.message()));
        } else if (auto const* x = lt::alert_cast<lt::torrent_error_alert>(a)) {
            b.alerts.push_back(make_alert(A_TORRENT_ERROR, id_of(x->handle), x->message()));
        } else if (auto const* x = lt::alert_cast<lt::file_error_alert>(a)) {
            b.alerts.push_back(make_alert(A_FILE_ERROR, id_of(x->handle), x->message()));
        } else if (auto const* x = lt::alert_cast<lt::hash_failed_alert>(a)) {
            auto const id = id_of(x->handle);
            m_piece_watch.erase({id, static_cast<int>(x->piece_index)});
            b.alerts.push_back(make_alert(A_HASH_FAILED, id, "", static_cast<int>(x->piece_index)));
        } else if (auto const* x = lt::alert_cast<lt::piece_finished_alert>(a)) {
            // Only pieces SDM handed over with add_piece() (every piece fires this).
            auto const id = id_of(x->handle);
            if (m_piece_watch.erase({id, static_cast<int>(x->piece_index)}) > 0)
                b.alerts.push_back(make_alert(A_PIECE_PASSED, id, "", static_cast<int>(x->piece_index)));
        } else if (auto const* x = lt::alert_cast<lt::listen_succeeded_alert>(a)) {
            b.alerts.push_back(make_alert(A_LISTEN_OK, "", x->address.to_string() + ":" + std::to_string(x->port),
                                          x->socket_type == lt::socket_type_t::tcp ? 1 : 0));
        } else if (auto const* x = lt::alert_cast<lt::listen_failed_alert>(a)) {
            b.alerts.push_back(make_alert(A_LISTEN_FAILED, "", x->message()));
        } else if (auto const* x = lt::alert_cast<lt::portmap_alert>(a)) {
            b.alerts.push_back(make_alert(A_PORTMAP, "", x->map_transport == lt::portmap_transport::upnp ? "UPnP" : "NAT-PMP",
                                          x->external_port));
        } else if (auto const* x = lt::alert_cast<lt::portmap_error_alert>(a)) {
            b.alerts.push_back(make_alert(A_PORTMAP_FAILED, "", x->message()));
        } else if (auto const* x = lt::alert_cast<lt::tracker_error_alert>(a)) {
            b.alerts.push_back(make_alert(A_TRACKER_ERROR, id_of(x->handle), x->message()));
        } else if (auto const* x = lt::alert_cast<lt::add_torrent_alert>(a)) {
            if (x->error) b.alerts.push_back(make_alert(A_ADD_FAILED, "", x->error.message()));
        }
        } catch (std::exception const& e) {
            std::fprintf(stderr, "[lt] dropped a %s alert: %s\n", a->what(), e.what());
        } catch (...) {
            std::fprintf(stderr, "[lt] dropped a %s alert\n", a->what());
        }
    }
    return b;
}

rust::Vec<uint8_t> Session::session_state() const {
    auto const params = m_ses->session_state(lt::session::save_dht_state | lt::session::save_extension_state
                                             | lt::session::save_ip_filter);
    auto const buf = lt::write_session_params_buf(params, lt::session::save_dht_state
                                                  | lt::session::save_extension_state | lt::session::save_ip_filter);
    rust::Vec<uint8_t> out;
    out.reserve(buf.size());
    for (char c : buf) out.push_back(static_cast<uint8_t>(c));
    return out;
}

SessionInfoFfi Session::info() const {
    SessionInfoFfi i{};
    i.listen_port = m_ses->listen_port();
    i.is_listening = m_ses->is_listening();
    i.dht_nodes = m_dht_nodes;
    i.torrents = static_cast<uint32_t>(m_by_id.size());
    i.paused = m_ses->is_paused();
    return i;
}

std::unique_ptr<Session> new_session(rust::Slice<const uint8_t> state, rust::Vec<SettingKV> const& settings) {
    lt::session_params params;
    if (state.size() > 0) {
        try {
            params = lt::read_session_params({reinterpret_cast<char const*>(state.data()), static_cast<std::ptrdiff_t>(state.size())},
                                             lt::session::save_dht_state | lt::session::save_extension_state);
        } catch (std::exception const&) {
            params = lt::session_params{};
        }
    }
    // Our settings replace anything stored with the state (which only keeps DHT data).
    lt::settings_pack pack = to_pack(settings);
    pack.set_int(lt::settings_pack::alert_mask,
                 lt::alert_category::status | lt::alert_category::error | lt::alert_category::storage
                     | lt::alert_category::port_mapping | lt::alert_category::tracker
                     // piece_finished_alert: the verdict on pieces given with add_piece().
                     | lt::alert_category::piece_progress);
    // SDM_TORRENT_DEBUG=1: every alert goes to stderr (the parent logs it).
    bool const debug = std::getenv("SDM_TORRENT_DEBUG") != nullptr;
    if (debug) pack.set_int(lt::settings_pack::alert_mask, lt::alert_category::all);
    params.settings = std::move(pack);
    // F-3.10: the disk I/O backend. Left unset, libtorrent 2.1.3 picks pread on Windows
    // (`default_disk_io_constructor`). SDM_TORRENT_DISK_IO=pread|mmap|posix overrides it,
    // for measuring (tests/swarm.rs `disk_backend_seeding`); "disabled" throws writes
    // away and reads zeros, a sink for benchmarks only (pair it with disable_hash_checks).
    // Read once here: changing the backend needs a sidecar restart.
    if (char const* io = std::getenv("SDM_TORRENT_DISK_IO")) {
        std::string const v(io);
        if (v == "pread") params.disk_io_constructor = lt::pread_disk_io_constructor;
        else if (v == "mmap") params.disk_io_constructor = lt::mmap_disk_io_constructor;
        else if (v == "posix") params.disk_io_constructor = lt::posix_disk_io_constructor;
        else if (v == "disabled") params.disk_io_constructor = lt::disabled_disk_io_constructor;
        else std::fprintf(stderr, "SDM_TORRENT_DISK_IO=%s unknown (pread|mmap|posix|disabled); using the default\n", io);
        if (debug) std::fprintf(stderr, "disk I/O backend: %s\n", io);
    }
    auto s = std::make_unique<Session>(std::move(params));
    s->m_debug = debug;
    return s;
}

rust::String lt_version() { return lstr(std::string("libtorrent ") + lt::version()); }

rust::Vec<StatKV> Session::stats() const {
    rust::Vec<StatKV> out;
    for (auto const& m : lt::session_stats_metrics()) {
        if (m.value_index < 0 || m.value_index >= static_cast<int>(m_counters.size())) continue;
        StatKV kv;
        kv.name = lstr(m.name);
        kv.value = m_counters[static_cast<std::size_t>(m.value_index)];
        out.push_back(std::move(kv));
    }
    return out;
}

rust::Vec<SettingKV> Session::get_settings(rust::Vec<rust::String> const& names, bool defaults) const {
    lt::settings_pack const pack = defaults ? lt::default_settings() : m_ses->get_settings();
    rust::Vec<SettingKV> out;
    for (auto const& n : names) {
        std::string const name(n.data(), n.size());
        int const idx = lt::setting_by_name(name);
        if (idx < 0) throw std::invalid_argument("invalid_argument: unknown libtorrent setting: " + name);
        SettingKV kv;
        kv.name = lstr(name);
        kv.int_value = 0;
        switch (idx & lt::settings_pack::type_mask) {
        case lt::settings_pack::string_type_base:
            kv.kind = 2;
            kv.str_value = lstr(pack.get_str(idx));
            break;
        case lt::settings_pack::bool_type_base:
            kv.kind = 1;
            kv.int_value = pack.get_bool(idx) ? 1 : 0;
            break;
        default:
            kv.kind = 0;
            kv.int_value = pack.get_int(idx);
        }
        out.push_back(std::move(kv));
    }
    return out;
}

PieceLayoutFfi Session::piece_layout(rust::Str id) const {
    auto const h = find(id);
    PieceLayoutFfi out{};
    for (auto const& u : h.url_seeds()) out.web_seeds.push_back(lstr(u));
    auto const ti = h.torrent_file();
    if (!ti) return out;
    auto const& fs = ti->layout();
    out.has_metadata = true;
    out.piece_length = fs.piece_length();
    out.num_pieces = fs.num_pieces();
    out.total_size = fs.total_size();
    out.name = lstr(fs.name());
    // Every file, padding included: SDM maps piece byte ranges onto them.
    for (auto const f : fs.file_range()) {
        std::string p = fs.file_path(f);
        for (auto& c : p) if (c == '\\') c = '/';
        out.files.push_back(PieceFileFfi{lstr(p), fs.file_offset(f), fs.file_size(f), fs.pad_file_at(f)});
    }
    return out;
}

WantedFfi Session::wanted_pieces(rust::Str id, uint32_t max) const {
    auto const h = find(id);
    WantedFfi out{};
    auto const ti = h.torrent_file();
    if (!ti) return out;
    auto const st = h.status(lt::torrent_handle::query_pieces);
    if (st.state == lt::torrent_status::checking_files || st.state == lt::torrent_status::checking_resume_data) {
        out.checking = true;
        return out;
    }
    if (st.is_seeding || st.is_finished) {
        out.finished = true;
        return out;
    }
    int const n = ti->num_pieces();
    auto const have = [&](int p) { return p < static_cast<int>(st.pieces.size()) && st.pieces.get_bit(lt::piece_index_t{p}); };
    auto const prios = h.get_piece_priorities();
    std::vector<int> avail;
    h.piece_availability(avail);
    // Pieces peers are downloading, with how many of their blocks have arrived. A piece
    // whose blocks are only requested counts as free: libtorrent requests far ahead (a
    // web seed up to 16 MiB at once), and add_piece() cancels those requests.
    std::vector<int> queued(static_cast<std::size_t>(n), -1);
    for (auto const& pp : h.get_download_queue()) {
        int const p = static_cast<int>(pp.piece_index);
        if (p < 0 || p >= n) continue;
        int done = 0;
        for (int b = 0; b < pp.blocks_in_piece; ++b)
            if (pp.blocks[b].state == lt::block_info::finished || pp.blocks[b].state == lt::block_info::writing) ++done;
        queued[static_cast<std::size_t>(p)] = done;
    }
    auto const prio = [&](int p) { return p < static_cast<int>(prios.size()) ? static_cast<int>(static_cast<std::uint8_t>(prios[static_cast<std::size_t>(p)])) : 4; };
    auto const av = [&](int p) { return p < static_cast<int>(avail.size()) ? avail[static_cast<std::size_t>(p)] : 0; };
    std::vector<int> free, busy;
    for (int p = 0; p < n; ++p) {
        if (have(p) || prio(p) == 0) continue;
        (queued[static_cast<std::size_t>(p)] > 0 ? busy : free).push_back(p);
    }
    bool const in_order = bool(st.flags & lt::torrent_flags::sequential_download);
    // Highest priority first (streaming deadlines are top priority); then pieces nobody
    // has asked a peer for; then pieces fewest peers have (none: only a mirror can give
    // them), unless downloading in order.
    std::stable_sort(free.begin(), free.end(), [&](int a, int b) {
        if (prio(a) != prio(b)) return prio(a) > prio(b);
        bool const ra = queued[static_cast<std::size_t>(a)] == 0, rb = queued[static_cast<std::size_t>(b)] == 0;
        if (ra != rb) return rb;
        if (!in_order && av(a) != av(b)) return av(a) < av(b);
        return a < b;
    });
    // Busy pieces with the most left to download first.
    std::stable_sort(busy.begin(), busy.end(), [&](int a, int b) {
        if (prio(a) != prio(b)) return prio(a) > prio(b);
        return queued[static_cast<std::size_t>(a)] < queued[static_cast<std::size_t>(b)];
    });
    for (std::size_t i = 0; i < free.size() && i < max; ++i) out.free.push_back(static_cast<uint32_t>(free[i]));
    for (std::size_t i = 0; i < busy.size() && i < max; ++i) out.busy.push_back(static_cast<uint32_t>(busy[i]));
    return out;
}

uint8_t Session::add_piece(rust::Str id, uint32_t piece, rust::Slice<const uint8_t> data) {
    auto const h = find(id);
    auto const ti = h.torrent_file();
    if (!ti) throw std::runtime_error("invalid_argument: metadata not received yet");
    if (piece >= static_cast<uint32_t>(ti->num_pieces())) throw std::runtime_error("invalid_argument: no such piece");
    lt::piece_index_t const pi{static_cast<int>(piece)};
    // v2-only torrents: a piece at the end of a file stops there (no padding).
    auto const need = static_cast<std::size_t>(ti->piece_size_for_req(pi));
    if (data.size() < need)
        throw std::runtime_error("invalid_argument: piece " + std::to_string(piece) + " is " + std::to_string(need)
                                 + " bytes, got " + std::to_string(data.size()));
    auto const st = h.status({});
    if (st.state == lt::torrent_status::checking_files || st.state == lt::torrent_status::checking_resume_data) return 2;
    if (st.is_seeding || h.have_piece(pi) || h.piece_priority(pi) == lt::dont_download) return 1;
    std::vector<char> buf(reinterpret_cast<char const*>(data.data()), reinterpret_cast<char const*>(data.data()) + need);
    m_piece_watch.insert({to_std(id), static_cast<int>(piece)});
    h.add_piece(pi, std::move(buf));
    return 0;
}

CreatedFfi create_torrent(rust::Str path, int32_t piece_size, rust::Vec<rust::String> const& trackers,
                          rust::Vec<rust::String> const& web_seeds, bool is_private, rust::Str comment, bool v1_only) {
    namespace fs = std::filesystem;
    fs::path const full = fs::absolute(fs::u8path(to_std(path)));
    auto files = lt::list_files(full.u8string(), lt::create_flags_t{});
    if (files.empty()) throw std::invalid_argument("invalid_argument: nothing to share at that path");
    lt::create_torrent t(std::move(files), piece_size, v1_only ? lt::create_torrent::v1_only : lt::create_flags_t{});
    int tier = 0;
    for (auto const& tr : trackers) t.add_tracker(std::string(tr.data(), tr.size()), tier++);
    for (auto const& ws : web_seeds) t.add_url_seed(std::string(ws.data(), ws.size()));
    t.set_priv(is_private);
    if (comment.size() > 0) t.set_comment(to_std(comment).c_str());
    t.set_creator("SDM");
    lt::error_code ec;
    lt::set_piece_hashes(t, full.parent_path().u8string(), ec);
    if (ec) throw std::runtime_error("io: hashing failed: " + ec.message());
    auto const buf = t.generate_buf();
    auto atp = lt::load_torrent_buffer({buf.data(), static_cast<std::ptrdiff_t>(buf.size())});
    CreatedFfi out;
    out.id = hex_id(atp.ti->info_hashes());
    out.bytes.reserve(buf.size());
    for (char c : buf) out.bytes.push_back(static_cast<uint8_t>(c));
    return out;
}

} // namespace sdm
