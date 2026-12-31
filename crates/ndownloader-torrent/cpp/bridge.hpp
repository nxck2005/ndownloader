#pragma once

#include <cstdint>
#include <map>
#include <memory>
#include <unordered_map>

#include <libtorrent/info_hash.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/torrent_handle.hpp>

#include "rust/cxx.h"

namespace ndownloader_lt {

enum class DiskIoMode : std::uint8_t;
enum class TorrentFormat : std::uint8_t;
enum class AlertKind : std::uint8_t;
struct SessionConfigFfi;
struct RenamedFileFfi;
struct AddTorrentParamsFfi;
struct TorrentStatusFfi;
struct AlertRecordFfi;

class SessionBridge {
public:
    explicit SessionBridge(std::unique_ptr<lt::session> session);
    ~SessionBridge();

    std::uint16_t listen_port() const;
    std::int64_t add_torrent(AddTorrentParamsFfi const& params);
    void connect_peer(std::int64_t id, rust::Str ip, std::uint16_t port) const;
    TorrentStatusFfi status(std::int64_t id) const;
    void pause_session();
    void resume_session();
    void pause_torrent(std::int64_t id) const;
    void resume_torrent(std::int64_t id) const;
    void force_recheck(std::int64_t id, bool keep_stopped) const;
    void move_storage(std::int64_t id, rust::Str new_dir) const;
    void save_resume_data(std::int64_t id, std::uint32_t flags) const;
    void remove_torrent(std::int64_t id, bool delete_partfile);
    rust::Vec<AlertRecordFfi> pop_alerts();

private:
    lt::torrent_handle require_handle(std::int64_t id) const;
    std::int64_t lookup_id(lt::torrent_handle const& h) const;
    std::int64_t take_removed_id(lt::info_hash_t const& ih);

    std::unique_ptr<lt::session> session_;
    std::int64_t next_id_ = 1;
    std::unordered_map<std::int64_t, lt::torrent_handle> handles_;
    std::map<lt::torrent_handle, std::int64_t> reverse_handles_;
    std::map<lt::info_hash_t, std::int64_t> removing_by_hash_;
};

std::unique_ptr<SessionBridge> create_session(SessionConfigFfi const& cfg);

rust::Vec<std::uint8_t> create_torrent_bytes(
    rust::Str root_path,
    std::int32_t piece_size,
    TorrentFormat format,
    bool is_private);

} // namespace ndownloader_lt
