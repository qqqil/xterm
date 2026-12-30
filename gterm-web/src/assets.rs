//! 内嵌的手机端资源：编译进二进制，部署时只需要拷一个可执行文件。

use std::sync::OnceLock;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

pub struct Asset {
    /// 对外的路径（不含开头的 `/`）
    pub path: &'static str,
    pub content_type: &'static str,
    pub bytes: &'static [u8],
}

pub static ASSETS: &[Asset] = &[
    Asset {
        path: "index.html",
        content_type: "text/html; charset=utf-8",
        bytes: include_bytes!("../web/index.html"),
    },
    Asset {
        path: "chat.html",
        content_type: "text/html; charset=utf-8",
        bytes: include_bytes!("../web/chat.html"),
    },
    Asset {
        path: "sw.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../web/sw.js"),
    },
    Asset {
        path: "manifest.webmanifest",
        content_type: "application/manifest+json",
        bytes: include_bytes!("../web/manifest.webmanifest"),
    },
    Asset {
        path: "assets/style.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("../web/style.css"),
    },
    Asset {
        path: "assets/chat.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("../web/chat.css"),
    },
    Asset {
        path: "assets/chat.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../web/chat.js"),
    },
    Asset {
        path: "assets/app.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../web/app.js"),
    },
    Asset {
        path: "assets/vendor/xterm.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../web/vendor/xterm.js"),
    },
    Asset {
        path: "assets/vendor/xterm.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("../web/vendor/xterm.css"),
    },
    Asset {
        path: "assets/vendor/addon-fit.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../web/vendor/addon-fit.js"),
    },
    Asset {
        path: "assets/icon-192.png",
        content_type: "image/png",
        bytes: include_bytes!("../web/icon-192.png"),
    },
    Asset {
        path: "assets/icon-512.png",
        content_type: "image/png",
        bytes: include_bytes!("../web/icon-512.png"),
    },
];

pub fn find(path: &str) -> Option<&'static Asset> {
    ASSETS.iter().find(|asset| asset.path == path)
}

/// 手机上的主界面：和终端里的 AI 代理聊天
pub fn chat() -> &'static Asset {
    find("chat.html").expect("chat.html 在资源表里")
}

/// 完整终端
pub fn terminal() -> &'static Asset {
    find("index.html").expect("index.html 在资源表里")
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 整个构建的 ETag：任何一个资源变了它就变
pub fn etag() -> &'static str {
    static ETAG: OnceLock<String> = OnceLock::new();
    ETAG.get_or_init(|| {
        let mut hash = FNV_OFFSET;
        for asset in ASSETS {
            for byte in asset.bytes {
                hash = (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME);
            }
        }
        format!("\"gterm-web-{hash:016x}\"")
    })
}

/// 带 `Cache-Control: no-cache` 与 ETag 的资源响应：每次都回源校验，但没变就只回 304
pub fn respond(asset: &'static Asset, request: &HeaderMap) -> Response {
    let etag = etag();
    let fresh = request
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|candidate| candidate.trim() == etag));

    let mut response = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        asset.bytes.into_response()
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(etag).expect("ETag 是 ASCII"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_asset_is_present_and_unique() {
        for asset in ASSETS {
            assert!(!asset.bytes.is_empty(), "{} 是空文件", asset.path);
            assert!(!asset.path.starts_with('/'), "{}", asset.path);
            assert_eq!(find(asset.path).map(|a| a.path), Some(asset.path));
        }
        for (i, a) in ASSETS.iter().enumerate() {
            for b in &ASSETS[i + 1..] {
                assert_ne!(a.path, b.path);
            }
        }
    }

    #[test]
    fn lookup_is_exact() {
        assert!(find("assets/../Cargo.toml").is_none());
        assert!(find("assets/nope.js").is_none());
        assert!(find("").is_none());
        assert!(find("assets/app.js").is_some());
    }

    #[test]
    fn etag_is_quoted_and_stable() {
        let first = etag();
        assert!(first.starts_with('"') && first.ends_with('"'), "{first}");
        assert_eq!(first, etag());
    }

    #[test]
    fn unchanged_assets_get_304() {
        let asset = find("assets/app.js").unwrap();
        let mut request = HeaderMap::new();
        let full = respond(asset, &request);
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()[header::CACHE_CONTROL], "no-cache");

        request.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(etag()).unwrap(),
        );
        assert_eq!(respond(asset, &request).status(), StatusCode::NOT_MODIFIED);

        request.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"gterm-web-0000000000000000\""),
        );
        assert_eq!(respond(asset, &request).status(), StatusCode::OK);
    }
}
