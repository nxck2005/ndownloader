#include "bridge.hpp"
#include "ndownloader-torrent/src/ffi.rs.h"

#include <algorithm>
#include <chrono>
#include <stdexcept>
#include <string>
#include <unordered_set>
#include <vector>

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/address.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/announce_entry.hpp>
#include <libtorrent/bencode.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/download_priority.hpp>
#include <libtorrent/error_code.hpp>
#include <libtorrent/file_storage.hpp>
#include <libtorrent/ip_filter.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/mmap_disk_io.hpp>
#include <libtorrent/peer_info.hpp>
#include <libtorrent/posix_disk_io.hpp>
#include <libtorrent/pread_disk_io.hpp>
#include <libtorrent/read_resume_data.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/storage_defs.hpp>
#include <libtorrent/torrent_flags.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/write_resume_data.hpp>

namespace ndownloader_lt {
namespace {

std::string to_hex_bytes(lt::span<char const> bytes) {
    static constexpr char kHex[] = "0123456789abcdef";
    std::string out;
    out.reserve(bytes.size() * 2);
    for (char c : bytes) {
        auto const b = static_cast<unsigned char>(c);
        out.push_back(kHex[b >> 4]);
        out.push_back(kHex[b & 0x0f]);
    }
    return out;
}

std::string hash_v1_hex(lt::info_hash_t const& ih) {
    if (!ih.has_v1()) {
        return {};
    }
    return to_hex_bytes(lt::span<char const>(ih.v1.data(), ih.v1.size()));
}

std::string hash_v2_hex(lt::info_hash_t const& ih) {
    if (!ih.has_v2()) {
        return {};
    }
    return to_hex_bytes(lt::span<char const>(ih.v2.data(), ih.v2.size()));
}

std::string partfile_name_for(lt::info_hash_t const& ih) {
    auto const best = ih.get_best();
    return "." + to_hex_bytes(lt::span<char const>(best.data(), best.size())) + ".parts";
}

rust::Vec<std::uint8_t> to_rust_bytes(std::vector<char> const& src) {
    rust::Vec<std::uint8_t> out;
    out.reserve(src.size());
    for (char c : src) {
        out.push_back(static_cast<std::uint8_t>(static_cast<unsigned char>(c)));
    }
    return out;
}

// Lossy UTF-8 conversion: never throws `std::invalid_argument` across `noexcept`
// cxx boundaries on non-English Windows OS error strings, Unix paths, or peer names.
inline rust::String lossy(std::string const& s) noexcept {
    return rust::String::lossy(s);
}

inline rust::String lossy(char const* s) noexcept {
    return s ? rust::String::lossy(s) : rust::String{};
}

// Mirrors Rust bitflag constants in `crates/ndownloader-torrent/src/lib.rs`.
constexpr std::uint32_t kFlagFlushDiskCache = 1u << 0;
constexpr std::uint32_t kFlagIfCountersChanged = 1u << 1;
constexpr std::uint32_t kFlagIfDownloadProgress = 1u << 2;
constexpr std::uint32_t kFlagIfConfigChanged = 1u << 3;
constexpr std::uint32_t kFlagIfStateChanged = 1u << 4;
constexpr std::uint32_t kFlagIfMetadataChanged = 1u << 5;

lt::resume_data_flags_t map_resume_flags(std::uint32_t bits) {
    // Never pass save_info_dict: `.torrent` metadata lives in `torrent_metadata`.
    lt::resume_data_flags_t flags{};
    if (bits & kFlagFlushDiskCache) flags |= lt::torrent_handle::flush_disk_cache;
    if (bits & kFlagIfCountersChanged) flags |= lt::torrent_handle::if_counters_changed;
    if (bits & kFlagIfDownloadProgress) flags |= lt::torrent_handle::if_download_progress;
    if (bits & kFlagIfConfigChanged) flags |= lt::torrent_handle::if_config_changed;
    if (bits & kFlagIfStateChanged) flags |= lt::torrent_handle::if_state_changed;
    if (bits & kFlagIfMetadataChanged) flags |= lt::torrent_handle::if_metadata_changed;
    return flags;
}

int map_enc_policy(EncryptionModeFfi mode) {
    switch (mode) {
        case EncryptionModeFfi::Prefer:
            return lt::settings_pack::pe_enabled;
        case EncryptionModeFfi::Require:
            return lt::settings_pack::pe_forced;
        case EncryptionModeFfi::Disable:
            return lt::settings_pack::pe_disabled;
    }
    return lt::settings_pack::pe_enabled;
}

lt::settings_pack build_settings_pack(SessionConfigFfi const& cfg) {
    lt::settings_pack pack = lt::default_settings();
    pack.set_str(lt::settings_pack::listen_interfaces, std::string(cfg.listen_interfaces));
    pack.set_bool(lt::settings_pack::enable_upnp, cfg.enable_upnp);
    pack.set_bool(lt::settings_pack::enable_natpmp, cfg.enable_natpmp);
    pack.set_bool(lt::settings_pack::enable_dht, cfg.enable_dht);
    pack.set_bool(lt::settings_pack::enable_lsd, cfg.enable_lsd);
    pack.set_int(lt::settings_pack::alert_queue_size, cfg.alert_queue_size);
    pack.set_int(lt::settings_pack::download_rate_limit, cfg.download_rate_limit);
    pack.set_int(lt::settings_pack::upload_rate_limit, cfg.upload_rate_limit);
    pack.set_int(lt::settings_pack::stop_tracker_timeout, cfg.stop_tracker_timeout);
    auto const enc = map_enc_policy(cfg.encryption_mode);
    pack.set_int(lt::settings_pack::in_enc_policy, enc);
    pack.set_int(lt::settings_pack::out_enc_policy, enc);
    pack.set_int(lt::settings_pack::active_downloads, cfg.active_downloads);
    pack.set_int(lt::settings_pack::active_seeds, cfg.active_seeds);
    pack.set_int(lt::settings_pack::active_limit, cfg.active_limit);
    pack.set_bool(
        lt::settings_pack::allow_multiple_connections_per_ip,
        cfg.allow_multiple_connections_per_ip);
    pack.set_int(lt::settings_pack::disk_io_write_mode, lt::settings_pack::enable_os_cache);
    pack.set_int(lt::settings_pack::disk_io_read_mode, lt::settings_pack::enable_os_cache);
    pack.set_int(
        lt::settings_pack::alert_mask,
        static_cast<int>(static_cast<std::uint32_t>(
            lt::alert_category::error
            | lt::alert_category::storage
            | lt::alert_category::status)));
    return pack;
}

void configure_peer_class_filter(lt::session& ses, bool apply_to_local) {
    lt::ip_filter f;
    if (apply_to_local) {
        auto const global_mask =
            1u << static_cast<std::uint32_t>(lt::session_handle::global_peer_class_id);
        f.add_rule(lt::make_address_v4("0.0.0.0"), lt::make_address_v4("255.255.255.255"), global_mask);
        f.add_rule(
            lt::make_address_v6("::"),
            lt::make_address_v6("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
            global_mask);
    }
    ses.set_peer_class_filter(f);
}

TorrentStatusFfi fill_torrent_status(
    std::int64_t id,
    lt::torrent_status const& st,
    std::shared_ptr<lt::torrent_info const> const& ti) {
    TorrentStatusFfi out;
    out.id = id;
    out.name = lossy(st.name);
    out.infohash_v1 = lossy(hash_v1_hex(st.info_hashes));
    out.infohash_v2 = lossy(hash_v2_hex(st.info_hashes));
    out.partfile_name = lossy(partfile_name_for(st.info_hashes));
    out.save_path = lossy(st.save_path);
    out.state = static_cast<std::uint8_t>(st.state);
    out.progress = st.progress;
    out.total_done = st.total_done;
    out.total_wanted_done = st.total_wanted_done;
    out.total_wanted = st.total_wanted;
    out.num_pieces = st.num_pieces;
    out.total_pieces = ti ? ti->num_pieces() : 0;
    out.piece_length = ti ? ti->piece_length() : 0;
    out.all_time_upload = st.all_time_upload;
    out.all_time_download = st.all_time_download;
    out.download_payload_rate = st.download_payload_rate;
    out.upload_payload_rate = st.upload_payload_rate;
    out.active_duration_secs = st.active_duration.count();
    out.finished_duration_secs = st.finished_duration.count();
    out.seeding_duration_secs = st.seeding_duration.count();
    out.num_seeds = st.num_seeds;
    out.num_peers = st.num_peers;
    out.list_seeds = st.list_seeds;
    out.list_peers = st.list_peers;
    out.queue_position = static_cast<std::int32_t>(st.queue_position);
    out.is_paused = static_cast<bool>(st.flags & lt::torrent_flags::paused);
    out.is_auto_managed = static_cast<bool>(st.flags & lt::torrent_flags::auto_managed);
    out.is_seeding = st.is_seeding;
    out.is_finished = st.is_finished;
    out.in_upload_mode = static_cast<bool>(st.flags & lt::torrent_flags::upload_mode);
    out.has_metadata = st.has_metadata;
    out.is_private = ti ? ti->priv() : false;
    out.is_v2_or_hybrid = st.info_hashes.has_v2();
    out.pex_disabled = static_cast<bool>(st.flags & lt::torrent_flags::disable_pex);
    out.dht_disabled = static_cast<bool>(st.flags & lt::torrent_flags::disable_dht);
    out.lsd_disabled = static_cast<bool>(st.flags & lt::torrent_flags::disable_lsd);
    out.has_download_progress_to_save =
        static_cast<bool>(st.need_save_resume_data & lt::torrent_handle::if_download_progress);
    out.error = st.errc ? lossy(st.errc.message()) : rust::String{};
    return out;
}

} // namespace

SessionBridge::SessionBridge(std::unique_ptr<lt::session> session)
    : session_(std::move(session)) {}

SessionBridge::~SessionBridge() = default;

std::unique_ptr<SessionBridge> create_session(SessionConfigFfi const& cfg) {
    lt::session_params sp(build_settings_pack(cfg));
    switch (cfg.disk_io) {
        case DiskIoMode::Pread:
            sp.disk_io_constructor = lt::pread_disk_io_constructor;
            break;
        case DiskIoMode::Mmap:
            sp.disk_io_constructor = lt::mmap_disk_io_constructor;
            break;
        case DiskIoMode::Posix:
            sp.disk_io_constructor = lt::posix_disk_io_constructor;
            break;
    }

    auto ses = std::make_unique<lt::session>(std::move(sp));
    if (cfg.apply_rate_limits_to_local_network) {
        configure_peer_class_filter(*ses, true);
    }

    return std::make_unique<SessionBridge>(std::move(ses));
}

void SessionBridge::apply_settings(SessionConfigFfi const& cfg, bool disable_pex) {
    try {
        session_->apply_settings(build_settings_pack(cfg));
        configure_peer_class_filter(*session_, cfg.apply_rate_limits_to_local_network);

        // PEX is controlled per-torrent; never clear `disable_pex` (or DHT/LSD) on BEP-27 private torrents.
        for (auto const& [_, h] : handles_) {
            if (!h.is_valid()) {
                continue;
            }
            auto ti = h.torrent_file();
            if (ti && ti->priv()) {
                h.set_flags(
                    lt::torrent_flags::disable_pex
                    | lt::torrent_flags::disable_dht
                    | lt::torrent_flags::disable_lsd);
                continue;
            }
            if (disable_pex) {
                h.set_flags(lt::torrent_flags::disable_pex);
            } else {
                h.unset_flags(lt::torrent_flags::disable_pex);
            }
        }
    } catch (...) {
    }
}

std::uint16_t SessionBridge::listen_port() const {
    try {
        return session_->listen_port();
    } catch (...) {
        return 0;
    }
}

std::int64_t SessionBridge::add_torrent(AddTorrentParamsFfi const& opts) {
    lt::add_torrent_params atp;

    if (!opts.resume_data.empty()) {
        lt::error_code ec;
        atp = lt::read_resume_data(
            lt::span<char const>(
                reinterpret_cast<char const*>(opts.resume_data.data()),
                opts.resume_data.size()),
            ec);
        if (ec) {
            throw std::runtime_error("read_resume_data failed: " + ec.message());
        }
        if (!opts.torrent_bytes.empty()) {
            lt::error_code ti_ec;
            auto ti_params = lt::load_torrent_buffer(
                lt::span<char const>(
                    reinterpret_cast<char const*>(opts.torrent_bytes.data()),
                    opts.torrent_bytes.size()),
                ti_ec,
                lt::load_torrent_limits{});
            if (ti_ec) {
                throw std::runtime_error("load_torrent_buffer failed: " + ti_ec.message());
            }
            atp.ti = std::move(ti_params.ti);
        }
    } else if (!opts.torrent_bytes.empty()) {
        lt::error_code ec;
        atp = lt::load_torrent_buffer(
            lt::span<char const>(
                reinterpret_cast<char const*>(opts.torrent_bytes.data()),
                opts.torrent_bytes.size()),
            ec,
            lt::load_torrent_limits{});
        if (ec) {
            throw std::runtime_error("load_torrent_buffer failed: " + ec.message());
        }
    } else if (!opts.magnet_uri.empty()) {
        lt::error_code ec;
        lt::parse_magnet_uri(std::string(opts.magnet_uri), atp, ec);
        if (ec) {
            throw std::runtime_error("parse_magnet_uri failed: " + ec.message());
        }
    } else {
        throw std::runtime_error("add_torrent requires torrent_bytes, magnet_uri, or resume_data");
    }

    if (!opts.extra_trackers.empty()) {
        std::unordered_set<std::string> seen(atp.trackers.begin(), atp.trackers.end());
        for (auto const& tr : opts.extra_trackers) {
            std::string url(tr);
            if (!url.empty() && seen.insert(url).second) {
                atp.trackers.push_back(std::move(url));
                atp.tracker_tiers.push_back(0);
            }
        }
    }

    atp.save_path = std::string(opts.save_dir);
    atp.storage_mode = lt::storage_mode_sparse;

    for (auto const& rf : opts.renamed_files) {
        atp.renamed_files[lt::file_index_t(rf.index)] = std::string(rf.path);
    }

    if (!opts.file_priorities.empty() && atp.ti) {
        auto const count = static_cast<std::size_t>(atp.ti->num_files());
        if (atp.file_priorities.size() < count) {
            atp.file_priorities.resize(count, lt::default_priority);
        }
        for (auto const& fp : opts.file_priorities) {
            if (fp.index >= 0 && static_cast<std::size_t>(fp.index) < count) {
                atp.file_priorities[static_cast<std::size_t>(fp.index)] =
                    lt::download_priority_t(fp.priority);
            }
        }
    }

    if (opts.upload_mode) {
        // Preview torrents must clear auto_managed and paused so libtorrent does
        // not exit upload_mode after 10 minutes or sit idle without fetching metadata.
        atp.flags |= lt::torrent_flags::upload_mode;
        atp.flags &= ~lt::torrent_flags::auto_managed;
        atp.flags &= ~lt::torrent_flags::paused;
    } else if (opts.paused) {
        atp.flags |= lt::torrent_flags::paused;
        atp.flags &= ~(lt::torrent_flags::auto_managed | lt::torrent_flags::upload_mode);
    } else {
        atp.flags |= lt::torrent_flags::auto_managed;
        atp.flags &= ~(lt::torrent_flags::paused | lt::torrent_flags::upload_mode);
    }

    if (opts.stop_when_ready) {
        atp.flags |= lt::torrent_flags::stop_when_ready;
    } else {
        atp.flags &= ~lt::torrent_flags::stop_when_ready;
    }

    bool const is_private = atp.ti && atp.ti->priv();
    if (is_private) {
        atp.flags |= lt::torrent_flags::disable_pex
            | lt::torrent_flags::disable_dht
            | lt::torrent_flags::disable_lsd;
    } else if (opts.disable_pex) {
        atp.flags |= lt::torrent_flags::disable_pex;
    } else {
        atp.flags &= ~lt::torrent_flags::disable_pex;
    }

    atp.flags |= lt::torrent_flags::duplicate_is_error | lt::torrent_flags::update_subscribe;

    lt::error_code ec;
    lt::torrent_handle h = session_->add_torrent(std::move(atp), ec);
    if (ec) {
        throw std::runtime_error("add_torrent failed: " + ec.message());
    }

    auto const id = next_id_++;
    handles_[id] = h;
    reverse_handles_[h] = id;
    return id;
}

lt::torrent_handle SessionBridge::require_handle(std::int64_t id) const {
    auto const it = handles_.find(id);
    if (it == handles_.end() || !it->second.is_valid()) {
        throw std::runtime_error("unknown or invalid torrent handle id");
    }
    return it->second;
}

std::int64_t SessionBridge::lookup_id(lt::torrent_handle const& h) const {
    auto const it = reverse_handles_.find(h);
    return it == reverse_handles_.end() ? 0 : it->second;
}

std::int64_t SessionBridge::take_removed_id(lt::info_hash_t const& ih) {
    auto const it = removing_by_hash_.find(ih);
    if (it == removing_by_hash_.end()) {
        return 0;
    }
    auto const id = it->second;
    removing_by_hash_.erase(it);
    return id;
}

void SessionBridge::connect_peer(std::int64_t id, rust::Str ip, std::uint16_t port) const {
    auto h = require_handle(id);
    lt::error_code ec;
    auto addr = lt::make_address(std::string(ip), ec);
    if (ec) {
        throw std::runtime_error("invalid peer ip: " + ec.message());
    }
    h.connect_peer(lt::tcp::endpoint(addr, port));
}

TorrentStatusFfi SessionBridge::status(std::int64_t id) const {
    auto h = require_handle(id);
    auto st = h.status(
        lt::torrent_handle::query_name
        | lt::torrent_handle::query_save_path
        | lt::torrent_handle::query_accurate_download_counters
        | lt::torrent_handle::query_torrent_file);
    return fill_torrent_status(id, st, st.torrent_file.lock());
}

void SessionBridge::pause_session() {
    try {
        session_->pause();
    } catch (...) {
    }
}

void SessionBridge::resume_session() {
    try {
        session_->resume();
    } catch (...) {
    }
}

void SessionBridge::pause_torrent(std::int64_t id) const {
    auto h = require_handle(id);
    h.unset_flags(lt::torrent_flags::auto_managed | lt::torrent_flags::stop_when_ready);
    h.pause();
}

void SessionBridge::resume_torrent(std::int64_t id) const {
    auto h = require_handle(id);
    h.clear_error();
    h.unset_flags(lt::torrent_flags::stop_when_ready | lt::torrent_flags::upload_mode);
    h.set_flags(lt::torrent_flags::auto_managed);
    h.resume();
}

void SessionBridge::force_recheck(std::int64_t id, bool keep_stopped) const {
    auto h = require_handle(id);
    // Clear disk error & upload_mode (libtorrent's force_recheck clears m_error
    // only after its early-return check and never clears upload_mode).
    h.clear_error();
    h.unset_flags(lt::torrent_flags::upload_mode);
    // Call force_recheck() first so libtorrent enters checking state before
    // stop_when_ready + auto_managed arm the post-check pause.
    h.force_recheck();
    if (keep_stopped) {
        h.set_flags(lt::torrent_flags::stop_when_ready | lt::torrent_flags::auto_managed);
    } else {
        h.unset_flags(lt::torrent_flags::stop_when_ready);
        h.set_flags(lt::torrent_flags::auto_managed);
        h.resume();
    }
}

void SessionBridge::move_storage(std::int64_t id, rust::Str new_dir) const {
    auto h = require_handle(id);
    h.move_storage(std::string(new_dir), lt::move_flags_t::fail_if_exist);
}

void SessionBridge::save_resume_data(std::int64_t id, std::uint32_t flags) const {
    auto h = require_handle(id);
    h.save_resume_data(map_resume_flags(flags));
}

void SessionBridge::remove_torrent(std::int64_t id, bool delete_partfile) {
    auto h = require_handle(id);
    auto const ih = h.info_hashes();
    handles_.erase(id);
    reverse_handles_.erase(h);

    lt::remove_flags_t flags{};
    if (delete_partfile) {
        removing_by_hash_[ih] = id;
        flags |= lt::session::delete_partfile;
    }
    session_->remove_torrent(h, flags);
}

void SessionBridge::set_file_priorities(
    std::int64_t id,
    rust::Slice<FilePriorityFfi const> priorities) const {
    auto h = require_handle(id);
    auto ti = h.torrent_file();
    if (!ti || priorities.empty()) {
        return;
    }
    auto list = h.get_file_priorities();
    auto const count = static_cast<std::size_t>(ti->num_files());
    if (list.size() < count) {
        list.resize(count, lt::default_priority);
    }
    for (auto const& fp : priorities) {
        if (fp.index >= 0 && static_cast<std::size_t>(fp.index) < list.size()) {
            list[static_cast<std::size_t>(fp.index)] = lt::download_priority_t(fp.priority);
        }
    }
    h.prioritize_files(list);
}

rust::Vec<std::int64_t> SessionBridge::file_progress(std::int64_t id) const {
    auto h = require_handle(id);
    std::vector<std::int64_t> raw;
    h.file_progress(raw, lt::torrent_handle::piece_granularity);
    rust::Vec<std::int64_t> out;
    out.reserve(raw.size());
    for (auto v : raw) {
        out.push_back(v);
    }
    return out;
}

rust::Vec<std::uint8_t> SessionBridge::file_priorities(std::int64_t id) const {
    auto h = require_handle(id);
    auto raw = h.get_file_priorities();
    rust::Vec<std::uint8_t> out;
    out.reserve(raw.size());
    for (auto p : raw) {
        out.push_back(static_cast<std::uint8_t>(p));
    }
    return out;
}

rust::Vec<std::uint8_t> SessionBridge::piece_states(std::int64_t id) const {
    auto h = require_handle(id);
    auto st = h.status(lt::torrent_handle::query_pieces);
    rust::Vec<std::uint8_t> out;
    out.reserve(static_cast<std::size_t>(st.pieces.size()));
    for (auto const idx : st.pieces.range()) {
        out.push_back(st.pieces.get_bit(idx) ? 1 : 0);
    }
    return out;
}

rust::Vec<TrackerInfoFfi> SessionBridge::trackers(std::int64_t id) const {
    auto h = require_handle(id);
    auto const list = h.trackers();
    auto const now = lt::clock_type::now();
    rust::Vec<TrackerInfoFfi> out;
    out.reserve(list.size());
    for (auto const& entry : list) {
        TrackerInfoFfi info;
        info.url = lossy(entry.url);
        info.tier = static_cast<std::int32_t>(entry.tier);
        info.working = false;
        info.updating = false;
        info.seeds = -1;
        info.peers = -1;
        info.fails = 0;
        info.next_announce_secs = 0;

        bool has_next = false;
        for (auto const& ep : entry.endpoints) {
            for (auto const pv : {lt::protocol_version::V1, lt::protocol_version::V2}) {
                auto const& ih = ep.info_hashes[pv];
                if (ih.updating) {
                    info.updating = true;
                }
                if (ih.fails == 0 && !ih.last_error && (ih.start_sent || ih.complete_sent)) {
                    info.working = true;
                }
                if (ih.scrape_complete > info.seeds) {
                    info.seeds = ih.scrape_complete;
                }
                if (ih.scrape_incomplete > info.peers) {
                    info.peers = ih.scrape_incomplete;
                }
                if (ih.fails > info.fails) {
                    info.fails = ih.fails;
                }
                if (info.message.empty()) {
                    if (!ih.message.empty()) {
                        info.message = lossy(ih.message);
                    } else if (ih.last_error) {
                        info.message = lossy(ih.last_error.message());
                    }
                }
                if (ih.next_announce != lt::time_point32::min()) {
                    auto const rem = std::chrono::duration_cast<std::chrono::seconds>(
                        lt::time_point(ih.next_announce) - now)
                                         .count();
                    auto const clamped = rem > 0 ? rem : 0;
                    if (!has_next || clamped < info.next_announce_secs) {
                        info.next_announce_secs = clamped;
                        has_next = true;
                    }
                }
            }
        }
        out.push_back(std::move(info));
    }
    return out;
}

void SessionBridge::add_tracker(std::int64_t id, rust::Str url, std::int32_t tier) const {
    auto h = require_handle(id);
    lt::announce_entry ae{std::string(url)};
    ae.tier = static_cast<std::uint8_t>(std::clamp<std::int32_t>(tier, 0, 255));
    h.add_tracker(ae);
}

void SessionBridge::remove_tracker(std::int64_t id, rust::Str url) const {
    auto h = require_handle(id);
    std::string const target(url);
    auto list = h.trackers();
    list.erase(
        std::remove_if(
            list.begin(),
            list.end(),
            [&](lt::announce_entry const& e) { return e.url == target; }),
        list.end());
    h.replace_trackers(list);
}

rust::Vec<PeerInfoFfi> SessionBridge::peers(std::int64_t id) const {
    auto h = require_handle(id);
    std::vector<lt::peer_info> raw;
    h.get_peer_info(raw);
    rust::Vec<PeerInfoFfi> out;
    out.reserve(raw.size());
    for (auto const& p : raw) {
        PeerInfoFfi info;
        auto const ep = p.remote_endpoint();
        info.endpoint = lossy(ep.address().to_string() + ":" + std::to_string(ep.port()));
        info.client = lossy(p.client);
        info.flags = static_cast<std::uint32_t>(p.flags);
        info.progress = p.progress;
        info.down_speed = p.payload_down_speed;
        info.up_speed = p.payload_up_speed;
        out.push_back(std::move(info));
    }
    return out;
}

rust::String SessionBridge::make_magnet_uri(std::int64_t id) const {
    auto h = require_handle(id);
    auto const st = h.status(lt::torrent_handle::query_name);
    lt::add_torrent_params atp;
    atp.info_hashes = st.info_hashes;
    atp.name = st.name;
    for (auto const& tr : h.trackers()) {
        atp.trackers.push_back(tr.url);
    }
    return lossy(lt::make_magnet_uri(atp));
}

void SessionBridge::set_torrent_rate_limits(
    std::int64_t id,
    std::int32_t download_bps,
    std::int32_t upload_bps) const {
    auto h = require_handle(id);
    h.set_download_limit(download_bps);
    h.set_upload_limit(upload_bps);
}

RateLimitsFfi SessionBridge::torrent_rate_limits(std::int64_t id) const {
    auto h = require_handle(id);
    RateLimitsFfi out{};
    out.download_bps = h.download_limit();
    out.upload_bps = h.upload_limit();
    return out;
}

void SessionBridge::post_torrent_updates() const {
    try {
        session_->post_torrent_updates(
            lt::torrent_handle::query_name
            | lt::torrent_handle::query_save_path
            | lt::torrent_handle::query_accurate_download_counters
            | lt::torrent_handle::query_torrent_file);
    } catch (...) {
    }
}

PoppedAlertsFfi SessionBridge::pop_alerts_batch() {
    PoppedAlertsFfi batch{};
    try {
        std::vector<lt::alert*> raw;
        session_->pop_alerts(&raw);

        auto& out = batch.alerts;
        for (lt::alert* a : raw) {
            try {
                if (auto* su = lt::alert_cast<lt::state_update_alert>(a)) {
                    batch.has_state_update = true;
                    auto const start = static_cast<std::int64_t>(batch.status_updates.size());
                    for (auto const& st : su->status) {
                        auto const id = lookup_id(st.handle);
                        if (id != 0) {
                            batch.status_updates.push_back(
                                fill_torrent_status(id, st, st.torrent_file.lock()));
                        }
                    }
                    auto const count = static_cast<std::int32_t>(
                        static_cast<std::int64_t>(batch.status_updates.size()) - start);
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::StateUpdate;
                    rec.torrent_id = start;
                    rec.error_code = count;
                    out.push_back(std::move(rec));
                } else if (auto* mr = lt::alert_cast<lt::metadata_received_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::MetadataReceived;
                    rec.torrent_id = lookup_id(mr->handle);
                    rec.message = lossy(mr->message());
                    if (auto ti = mr->handle.torrent_file()) {
                        lt::add_torrent_params tmp;
                        tmp.ti = std::const_pointer_cast<lt::torrent_info>(ti);
                        auto buf = lt::write_torrent_file_buf(
                            tmp, lt::write_flags::allow_missing_piece_layer);
                        rec.payload = to_rust_bytes(buf);
                    }
                    out.push_back(std::move(rec));
                } else if (auto* sr = lt::alert_cast<lt::save_resume_data_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::SaveResumeData;
                    rec.torrent_id = lookup_id(sr->handle);
                    rec.message = lossy(sr->message());
                    auto buf = lt::write_resume_data_buf(sr->params);
                    rec.payload = to_rust_bytes(buf);
                    out.push_back(std::move(rec));
                } else if (auto* srf = lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::SaveResumeDataFailed;
                    rec.torrent_id = lookup_id(srf->handle);
                    rec.error_code = srf->error.value();
                    rec.is_not_modified = (srf->error == lt::errors::resume_data_not_modified);
                    rec.message = lossy(srf->error.message());
                    out.push_back(std::move(rec));
                } else if (auto* fr = lt::alert_cast<lt::fastresume_rejected_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::FastresumeRejected;
                    rec.torrent_id = lookup_id(fr->handle);
                    rec.error_code = fr->error.value();
                    // libtorrent 2.1.3 translates missing-file ENOENT into mismatching_file_size.
                    rec.is_missing_file =
                        (fr->error == boost::system::errc::no_such_file_or_directory)
                        || (fr->error == lt::errors::mismatching_file_size);
                    rec.message = lossy(fr->message());
                    out.push_back(std::move(rec));
                } else if (auto* td = lt::alert_cast<lt::torrent_deleted_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::TorrentDeleted;
                    rec.torrent_id = take_removed_id(td->info_hashes);
                    rec.message = lossy(td->message());
                    out.push_back(std::move(rec));
                } else if (auto* tdf = lt::alert_cast<lt::torrent_delete_failed_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::TorrentDeleteFailed;
                    rec.torrent_id = take_removed_id(tdf->info_hashes);
                    rec.error_code = tdf->error.value();
                    rec.message = tdf->error ? lossy(tdf->error.message()) : rust::String{};
                    out.push_back(std::move(rec));
                } else if (auto* sm = lt::alert_cast<lt::storage_moved_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::StorageMoved;
                    rec.torrent_id = lookup_id(sm->handle);
                    rec.message = lossy(sm->storage_path());
                    out.push_back(std::move(rec));
                } else if (auto* smf = lt::alert_cast<lt::storage_moved_failed_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::StorageMovedFailed;
                    rec.torrent_id = lookup_id(smf->handle);
                    rec.error_code = smf->error.value();
                    if (smf->error) {
                        rec.message = lossy(smf->error.message());
                    } else {
                        char const* fp = smf->file_path();
                        if (fp && *fp) {
                            rec.message = lossy(std::string("destination file already exists: ") + fp);
                        } else {
                            rec.message = "destination already has a file with the same name";
                        }
                    }
                    out.push_back(std::move(rec));
                } else if (auto* tf = lt::alert_cast<lt::torrent_finished_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::TorrentFinished;
                    rec.torrent_id = lookup_id(tf->handle);
                    rec.message = lossy(tf->message());
                    out.push_back(std::move(rec));
                } else if (auto* cf = lt::alert_cast<lt::cache_flushed_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::CacheFlushed;
                    rec.torrent_id = lookup_id(cf->handle);
                    rec.message = lossy(cf->message());
                    out.push_back(std::move(rec));
                } else if (auto* tc = lt::alert_cast<lt::torrent_checked_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::TorrentChecked;
                    rec.torrent_id = lookup_id(tc->handle);
                    rec.message = lossy(tc->message());
                    out.push_back(std::move(rec));
                } else if (auto* tp = lt::alert_cast<lt::torrent_paused_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::TorrentPaused;
                    rec.torrent_id = lookup_id(tp->handle);
                    rec.message = lossy(tp->message());
                    out.push_back(std::move(rec));
                } else if (auto* fe = lt::alert_cast<lt::file_error_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::FileError;
                    rec.torrent_id = lookup_id(fe->handle);
                    rec.error_code = fe->error.value();
                    char const* fname = fe->filename();
                    if (fname && *fname) {
                        rec.message = lossy(std::string(fname) + ": " + fe->error.message());
                    } else if (fe->error) {
                        rec.message = lossy(fe->error.message());
                    } else {
                        rec.message = lossy(fe->message());
                    }
                    out.push_back(std::move(rec));
                } else if (auto* te = lt::alert_cast<lt::torrent_error_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::TorrentError;
                    rec.torrent_id = lookup_id(te->handle);
                    rec.error_code = te->error.value();
                    rec.message = lossy(te->error.message());
                    out.push_back(std::move(rec));
                } else if (auto* fp = lt::alert_cast<lt::file_prio_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::FilePrio;
                    rec.torrent_id = lookup_id(fp->handle);
                    rec.error_code = fp->error.value();
                    rec.message = fp->error ? lossy(fp->error.message()) : lossy(fp->message());
                    out.push_back(std::move(rec));
                } else if (auto* sc = lt::alert_cast<lt::state_changed_alert>(a)) {
                    AlertRecordFfi rec{};
                    rec.kind = AlertKind::StateChanged;
                    rec.torrent_id = lookup_id(sc->handle);
                    rec.error_code = static_cast<std::int32_t>(sc->state);
                    rec.message = lossy(sc->message());
                    out.push_back(std::move(rec));
                }
            } catch (...) {
            }
        }
    } catch (...) {
    }
    return batch;
}

ParsedTorrentFfi parse_torrent_bytes(rust::Slice<std::uint8_t const> bytes) {
    lt::error_code ec;
    auto atp = lt::load_torrent_buffer(
        lt::span<char const>(reinterpret_cast<char const*>(bytes.data()), bytes.size()),
        ec,
        lt::load_torrent_limits{});
    if (ec || !atp.ti) {
        throw std::runtime_error(
            "parse_torrent_bytes failed: " + (ec ? ec.message() : "missing torrent info"));
    }
    auto const& ti = *atp.ti;
    auto const& fs = ti.layout();

    ParsedTorrentFfi out;
    out.name = lossy(ti.name());
    out.infohash_v1 = lossy(hash_v1_hex(ti.info_hashes()));
    out.infohash_v2 = lossy(hash_v2_hex(ti.info_hashes()));
    out.total_size = static_cast<std::uint64_t>(std::max<std::int64_t>(0, ti.total_size()));
    out.piece_length = ti.piece_length();
    out.num_pieces = ti.num_pieces();
    out.is_private = ti.priv();
    out.comment = lossy(atp.comment);
    out.created_by = lossy(atp.created_by);

    for (auto const& tr : atp.trackers) {
        out.trackers.push_back(lossy(tr));
    }

    std::uint64_t real_total = 0;
    for (int i = 0; i < fs.num_files(); ++i) {
        lt::file_index_t const idx(i);
        if (fs.file_flags(idx) & lt::file_storage::flag_pad_file) {
            continue;
        }
        auto const sz = static_cast<std::uint64_t>(std::max<std::int64_t>(0, fs.file_size(idx)));
        real_total += sz;
        ParsedFileFfi f;
        f.index = i;
        f.raw_path = lossy(fs.file_path(idx));
        f.size = sz;
        out.files.push_back(std::move(f));
    }
    out.total_size = real_total;
    return out;
}

ParsedMagnetFfi parse_magnet_uri(rust::Str uri) {
    lt::add_torrent_params atp;
    lt::error_code ec;
    lt::parse_magnet_uri(std::string(uri), atp, ec);
    if (ec) {
        throw std::runtime_error("parse_magnet_uri failed: " + ec.message());
    }
    ParsedMagnetFfi out;
    out.display_name = lossy(atp.name);
    out.infohash_v1 = lossy(hash_v1_hex(atp.info_hashes));
    out.infohash_v2 = lossy(hash_v2_hex(atp.info_hashes));
    for (auto const& tr : atp.trackers) {
        out.trackers.push_back(lossy(tr));
    }
    return out;
}

rust::Vec<std::uint8_t> create_torrent_bytes(
    rust::Str root_path,
    std::int32_t piece_size,
    TorrentFormat format,
    bool is_private) {
    std::string target(root_path);
    while (target.size() > 1 && (target.back() == '/' || target.back() == '\\')) {
        if (target.size() == 3 && target[1] == ':') {
            break;
        }
        target.pop_back();
    }
    auto files = lt::list_files(target);
    if (files.empty()) {
        throw std::runtime_error("create_torrent_bytes: no files found at " + target);
    }

    lt::create_flags_t flags{};
    switch (format) {
        case TorrentFormat::V1Only:
            flags |= lt::create_torrent::v1_only;
            break;
        case TorrentFormat::V2Only:
            flags |= lt::create_torrent::v2_only;
            break;
        case TorrentFormat::Hybrid:
            break;
    }

    lt::create_torrent t(std::move(files), piece_size, flags);
    t.set_priv(is_private);

    std::string parent_dir = ".";
    auto const slash = target.find_last_of("/\\");
    if (slash != std::string::npos) {
        if (slash == 0) {
            parent_dir = target.substr(0, 1);
        } else if (slash == 2 && target[1] == ':') {
            parent_dir = target.substr(0, 3);
        } else {
            parent_dir = target.substr(0, slash);
        }
    }
    lt::error_code ec;
    lt::set_piece_hashes(t, parent_dir, ec);
    if (ec) {
        throw std::runtime_error("set_piece_hashes failed: " + ec.message());
    }

    std::vector<char> encoded;
    lt::bencode(std::back_inserter(encoded), t.generate());
    return to_rust_bytes(encoded);
}

} // namespace ndownloader_lt
