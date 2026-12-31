#include "bridge.hpp"
#include "ndownloader-torrent/src/ffi.rs.h"

#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/address.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/bencode.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/error_code.hpp>
#include <libtorrent/ip_filter.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/mmap_disk_io.hpp>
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

} // namespace

SessionBridge::SessionBridge(std::unique_ptr<lt::session> session)
    : session_(std::move(session)) {}

SessionBridge::~SessionBridge() = default;

std::unique_ptr<SessionBridge> create_session(SessionConfigFfi const& cfg) {
    lt::settings_pack pack = lt::default_settings();
    pack.set_str(lt::settings_pack::listen_interfaces, std::string(cfg.listen_interfaces));
    pack.set_bool(lt::settings_pack::enable_upnp, cfg.enable_upnp);
    pack.set_bool(lt::settings_pack::enable_natpmp, cfg.enable_natpmp);
    pack.set_bool(lt::settings_pack::enable_dht, cfg.enable_dht);
    pack.set_bool(lt::settings_pack::enable_lsd, cfg.enable_lsd);
    pack.set_int(lt::settings_pack::alert_queue_size, cfg.alert_queue_size);
    pack.set_int(lt::settings_pack::download_rate_limit, cfg.download_rate_limit);
    pack.set_int(lt::settings_pack::upload_rate_limit, cfg.upload_rate_limit);
    pack.set_bool(
        lt::settings_pack::allow_multiple_connections_per_ip,
        cfg.allow_multiple_connections_per_ip);
    pack.set_int(
        lt::settings_pack::alert_mask,
        static_cast<int>(static_cast<std::uint32_t>(
            lt::alert_category::error
            | lt::alert_category::storage
            | lt::alert_category::status)));

    lt::session_params sp(std::move(pack));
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
        lt::ip_filter f;
        auto const global_mask =
            1u << static_cast<std::uint32_t>(lt::session_handle::global_peer_class_id);
        f.add_rule(lt::make_address_v4("0.0.0.0"), lt::make_address_v4("255.255.255.255"), global_mask);
        f.add_rule(
            lt::make_address_v6("::"),
            lt::make_address_v6("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
            global_mask);
        ses->set_peer_class_filter(f);
    }

    return std::make_unique<SessionBridge>(std::move(ses));
}

std::uint16_t SessionBridge::listen_port() const {
    return session_->listen_port();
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

    atp.save_path = std::string(opts.save_dir);
    atp.storage_mode = lt::storage_mode_sparse;

    for (auto const& rf : opts.renamed_files) {
        atp.renamed_files[lt::file_index_t(rf.index)] = std::string(rf.path);
    }

    if (opts.upload_mode) {
        // Preview torrents must clear auto_managed and paused so libtorrent does
        // not exit upload_mode after 10 minutes or sit idle without fetching metadata.
        atp.flags |= lt::torrent_flags::upload_mode;
        atp.flags &= ~lt::torrent_flags::auto_managed;
        atp.flags &= ~lt::torrent_flags::paused;
    } else if (opts.paused) {
        atp.flags |= lt::torrent_flags::paused;
        atp.flags &= ~lt::torrent_flags::auto_managed;
    } else {
        atp.flags |= lt::torrent_flags::auto_managed;
        atp.flags &= ~lt::torrent_flags::paused;
    }

    if (opts.stop_when_ready) {
        atp.flags |= lt::torrent_flags::stop_when_ready;
    } else {
        atp.flags &= ~lt::torrent_flags::stop_when_ready;
    }

    if (opts.disable_pex) {
        atp.flags |= lt::torrent_flags::disable_pex;
    } else {
        atp.flags &= ~lt::torrent_flags::disable_pex;
    }

    atp.flags |= lt::torrent_flags::duplicate_is_error;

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
        | lt::torrent_handle::query_accurate_download_counters);
    auto ti = h.torrent_file();

    TorrentStatusFfi out;
    out.id = id;
    out.name = st.name;
    out.infohash_v1 = hash_v1_hex(st.info_hashes);
    out.infohash_v2 = hash_v2_hex(st.info_hashes);
    out.partfile_name = partfile_name_for(st.info_hashes);
    out.save_path = st.save_path;
    out.state = static_cast<std::uint8_t>(st.state);
    out.progress = st.progress;
    out.total_done = st.total_done;
    out.total_wanted_done = st.total_wanted_done;
    out.total_wanted = st.total_wanted;
    out.num_pieces = st.num_pieces;
    out.piece_length = ti ? ti->piece_length() : 0;
    out.all_time_upload = st.all_time_upload;
    out.all_time_download = st.all_time_download;
    out.download_payload_rate = st.download_payload_rate;
    out.upload_payload_rate = st.upload_payload_rate;
    out.is_paused = static_cast<bool>(st.flags & lt::torrent_flags::paused);
    out.is_auto_managed = static_cast<bool>(st.flags & lt::torrent_flags::auto_managed);
    out.is_seeding = st.is_seeding;
    out.is_finished = st.is_finished;
    out.has_metadata = st.has_metadata;
    out.is_private = ti ? ti->priv() : false;
    out.pex_disabled = static_cast<bool>(st.flags & lt::torrent_flags::disable_pex);
    out.dht_disabled = static_cast<bool>(st.flags & lt::torrent_flags::disable_dht);
    out.lsd_disabled = static_cast<bool>(st.flags & lt::torrent_flags::disable_lsd);
    out.has_download_progress_to_save =
        static_cast<bool>(st.need_save_resume_data & lt::torrent_handle::if_download_progress);
    out.error = st.errc ? st.errc.message() : std::string{};
    return out;
}

void SessionBridge::pause_session() {
    session_->pause();
}

void SessionBridge::resume_session() {
    session_->resume();
}

void SessionBridge::pause_torrent(std::int64_t id) const {
    auto h = require_handle(id);
    h.unset_flags(lt::torrent_flags::auto_managed);
    h.pause();
}

void SessionBridge::resume_torrent(std::int64_t id) const {
    auto h = require_handle(id);
    h.set_flags(lt::torrent_flags::auto_managed);
    h.resume();
}

void SessionBridge::force_recheck(std::int64_t id, bool keep_stopped) const {
    auto h = require_handle(id);
    // Call force_recheck() first so libtorrent enters checking state before
    // stop_when_ready + auto_managed arm the post-check pause.
    h.force_recheck();
    if (keep_stopped) {
        h.set_flags(lt::torrent_flags::stop_when_ready | lt::torrent_flags::auto_managed);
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
    removing_by_hash_[ih] = id;

    lt::remove_flags_t flags{};
    if (delete_partfile) {
        flags |= lt::session::delete_partfile;
    }
    session_->remove_torrent(h, flags);
}

rust::Vec<AlertRecordFfi> SessionBridge::pop_alerts() {
    std::vector<lt::alert*> raw;
    session_->pop_alerts(&raw);

    rust::Vec<AlertRecordFfi> out;
    for (lt::alert* a : raw) {
        if (auto* mr = lt::alert_cast<lt::metadata_received_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::MetadataReceived;
            rec.torrent_id = lookup_id(mr->handle);
            rec.error_code = 0;
            rec.is_not_modified = false;
            rec.message = mr->message();
            if (auto ti = mr->handle.torrent_file()) {
                lt::add_torrent_params tmp;
                tmp.ti = std::const_pointer_cast<lt::torrent_info>(ti);
                auto buf =
                    lt::write_torrent_file_buf(tmp, lt::write_flags::allow_missing_piece_layer);
                rec.payload = to_rust_bytes(buf);
            }
            out.push_back(std::move(rec));
        } else if (auto* sr = lt::alert_cast<lt::save_resume_data_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::SaveResumeData;
            rec.torrent_id = lookup_id(sr->handle);
            rec.error_code = 0;
            rec.is_not_modified = false;
            rec.message = sr->message();
            auto buf = lt::write_resume_data_buf(sr->params);
            rec.payload = to_rust_bytes(buf);
            out.push_back(std::move(rec));
        } else if (auto* srf = lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::SaveResumeDataFailed;
            rec.torrent_id = lookup_id(srf->handle);
            rec.error_code = srf->error.value();
            rec.is_not_modified = (srf->error == lt::errors::resume_data_not_modified);
            rec.message = srf->error.message();
            out.push_back(std::move(rec));
        } else if (auto* fr = lt::alert_cast<lt::fastresume_rejected_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::FastresumeRejected;
            rec.torrent_id = lookup_id(fr->handle);
            rec.error_code = fr->error.value();
            rec.is_not_modified = false;
            rec.message = fr->message();
            out.push_back(std::move(rec));
        } else if (auto* td = lt::alert_cast<lt::torrent_deleted_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::TorrentDeleted;
            rec.torrent_id = take_removed_id(td->info_hashes);
            rec.error_code = 0;
            rec.is_not_modified = false;
            rec.message = td->message();
            out.push_back(std::move(rec));
        } else if (auto* tdf = lt::alert_cast<lt::torrent_delete_failed_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::TorrentDeleteFailed;
            rec.torrent_id = take_removed_id(tdf->info_hashes);
            rec.error_code = tdf->error.value();
            rec.is_not_modified = false;
            rec.message = tdf->error ? tdf->error.message() : std::string{};
            out.push_back(std::move(rec));
        } else if (auto* sm = lt::alert_cast<lt::storage_moved_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::StorageMoved;
            rec.torrent_id = lookup_id(sm->handle);
            rec.error_code = 0;
            rec.is_not_modified = false;
            rec.message = std::string(sm->storage_path());
            out.push_back(std::move(rec));
        } else if (auto* smf = lt::alert_cast<lt::storage_moved_failed_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::StorageMovedFailed;
            rec.torrent_id = lookup_id(smf->handle);
            rec.error_code = smf->error.value();
            rec.is_not_modified = false;
            rec.message = smf->error.message();
            out.push_back(std::move(rec));
        } else if (auto* tf = lt::alert_cast<lt::torrent_finished_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::TorrentFinished;
            rec.torrent_id = lookup_id(tf->handle);
            rec.error_code = 0;
            rec.is_not_modified = false;
            rec.message = tf->message();
            out.push_back(std::move(rec));
        } else if (auto* tc = lt::alert_cast<lt::torrent_checked_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::TorrentChecked;
            rec.torrent_id = lookup_id(tc->handle);
            rec.error_code = 0;
            rec.is_not_modified = false;
            rec.message = tc->message();
            out.push_back(std::move(rec));
        } else if (auto* tp = lt::alert_cast<lt::torrent_paused_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::TorrentPaused;
            rec.torrent_id = lookup_id(tp->handle);
            rec.error_code = 0;
            rec.is_not_modified = false;
            rec.message = tp->message();
            out.push_back(std::move(rec));
        } else if (auto* te = lt::alert_cast<lt::torrent_error_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::TorrentError;
            rec.torrent_id = lookup_id(te->handle);
            rec.error_code = te->error.value();
            rec.is_not_modified = false;
            rec.message = te->error.message();
            out.push_back(std::move(rec));
        } else if (auto* sc = lt::alert_cast<lt::state_changed_alert>(a)) {
            AlertRecordFfi rec;
            rec.kind = AlertKind::StateChanged;
            rec.torrent_id = lookup_id(sc->handle);
            rec.error_code = static_cast<std::int32_t>(sc->state);
            rec.is_not_modified = false;
            rec.message = sc->message();
            out.push_back(std::move(rec));
        }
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
