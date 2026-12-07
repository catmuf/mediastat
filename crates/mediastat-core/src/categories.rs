use serde::{Deserialize, Serialize};

use crate::i18n::{active_language, t_for, Language};

/// Known image file extensions (lowercase, without leading dot).
pub const KNOWN_IMAGE_EXTS: &[&str] = &[
    // Raster & Raw
    "bmp", "dib", "tga", "icb", "vda", "vst", "ppm", "pgm", "pbm", "pnm", "pam", "pfm", "qoi",
    "hdr", "exr", "psd", "psb", "pcx", "sgi", "rgb", "rgba",
    // TIFF & Camera RAW
    "tif", "tiff", "dng", "cr2", "cr3", "nef", "nrw", "arw", "srf", "sr2", "orf", "rw2", "raf",
    "pef", "srw", "raw", "rwl", "x3f", "erf", "mrw", "kdc", "dcr", "mos", "iiq", "3fr", "fff",
    "mef", "mdc",
    // Web & mobile
    "png", "apng", "jpg", "jpeg", "jpe", "jfif", "jif", "mpo", "webp", "gif", "heic", "heif",
    "hif", "heics", "avif", "avifs", "jp2", "j2k", "jpf", "jpx", "jxl", "ico",
];

/// Known video file extensions (lowercase, without leading dot).
pub const KNOWN_VIDEO_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "qt", "mkv", "webm", "avi", "divx", "wmv", "asf", "flv", "f4v", "3gp",
    "3g2", "ts", "mts", "m2ts", "tp", "trp", "mpg", "mpeg", "mpe", "vob", "m2v", "m1v", "mod",
    "ogv", "ogm", "mxf", "rm", "rmvb", "vfw", "y4m", "yuv", "braw", "r3d", "crm", "dv", "dif",
    "gxf", "lxf", "cin", "dpx", "mkv3d", "mk3d", "ismv", "wtv", "dvr-ms",
];

/// Image formats directly decodable on demand by the GUI Inspector thumbnail previewer.
const PREVIEWABLE_IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "bmp", "dib", "gif", "webp", "tif", "tiff", "tga",
];

pub fn is_known_image_ext(ext_lower: &str) -> bool {
    KNOWN_IMAGE_EXTS.contains(&ext_lower)
}

pub fn is_known_video_ext(ext_lower: &str) -> bool {
    KNOWN_VIDEO_EXTS.contains(&ext_lower)
}

pub fn is_previewable_image_ext(ext_lower: &str) -> bool {
    PREVIEWABLE_IMAGE_EXTS.contains(&ext_lower)
}

/// High-level file category for Advanced Search filtering, Categories panel, badges, and analytics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileCategory {
    Image,
    Video,
    Audio,
    Document,
    CadBim3d,
    GisMapping,
    EngineeringSim,
    DesignFonts,
    ArchiveDisk,
    DiskImagesVm,
    ExecutableCode,
    DatabaseMail,
    TempBackup,
    Other,
}

impl FileCategory {
    pub const ALL: [Self; 14] = [
        Self::Image,
        Self::Video,
        Self::Audio,
        Self::Document,
        Self::CadBim3d,
        Self::GisMapping,
        Self::EngineeringSim,
        Self::DesignFonts,
        Self::ArchiveDisk,
        Self::DiskImagesVm,
        Self::ExecutableCode,
        Self::DatabaseMail,
        Self::TempBackup,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        self.label_for(active_language())
    }

    pub fn label_for(self, lang: Language) -> &'static str {
        match self {
            Self::Image => t_for(lang, "Imágenes", "Images"),
            Self::Video => t_for(lang, "Vídeos", "Videos"),
            Self::Audio => "Audio",
            Self::Document => t_for(lang, "Documentos / Office", "Documents / Office"),
            Self::CadBim3d => "CAD / BIM / 3D",
            Self::GisMapping => t_for(lang, "GIS / Cartografía", "GIS / Mapping"),
            Self::EngineeringSim => t_for(lang, "Simulación / Ingeniería", "Engineering / Simulation"),
            Self::DesignFonts => t_for(lang, "Diseño / Edición / Fuentes", "Design / Editing / Fonts"),
            Self::ArchiveDisk => t_for(lang, "Comprimidos", "Archives"),
            Self::DiskImagesVm => t_for(lang, "Imágenes de Disco / VMs", "Disk Images / VMs"),
            Self::ExecutableCode => t_for(lang, "Ejecutables / Código", "Executables / Code"),
            Self::DatabaseMail => t_for(lang, "BD / Correo", "Databases / Mail"),
            Self::TempBackup => t_for(lang, "Temporales / Backups / Logs", "Temp / Backups / Logs"),
            Self::Other => t_for(lang, "Otros", "Other"),
        }
    }

    pub fn short_label(self) -> &'static str {
        self.short_label_for(active_language())
    }

    pub fn short_label_for(self, lang: Language) -> &'static str {
        match self {
            Self::Image => t_for(lang, "Imagen", "Image"),
            Self::Video => t_for(lang, "Vídeo", "Video"),
            Self::Audio => "Audio",
            Self::Document => "Docs",
            Self::CadBim3d => "CAD/3D",
            Self::GisMapping => "GIS",
            Self::EngineeringSim => t_for(lang, "Sim/Ing.", "Eng/Sim"),
            Self::DesignFonts => t_for(lang, "Diseño", "Design"),
            Self::ArchiveDisk => t_for(lang, "Comprim.", "Archive"),
            Self::DiskImagesVm => "ISO/VM",
            Self::ExecutableCode => t_for(lang, "Ejec.", "Exec"),
            Self::DatabaseMail => t_for(lang, "BD/Mail", "DB/Mail"),
            Self::TempBackup => t_for(lang, "Temp/Bak", "Temp/Bak"),
            Self::Other => t_for(lang, "Otro", "Other"),
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Image => "🖼",
            Self::Video => "🎬",
            Self::Audio => "🎵",
            Self::Document => "📄",
            Self::CadBim3d => "📐",
            Self::GisMapping => "🌐",
            Self::EngineeringSim => "📊",
            Self::DesignFonts => "🎨",
            Self::ArchiveDisk => "📦",
            Self::DiskImagesVm => "💿",
            Self::ExecutableCode => "⚙",
            Self::DatabaseMail => "🗄",
            Self::TempBackup => "♻",
            Self::Other => "📁",
        }
    }

    pub fn accent_rgb(self) -> [u8; 3] {
        match self {
            Self::Image => [46, 204, 113],
            Self::Video => [65, 131, 215],
            Self::Audio => [243, 180, 52],
            Self::Document => [220, 72, 76],
            Self::CadBim3d => [56, 189, 248],
            Self::GisMapping => [20, 184, 166],
            Self::EngineeringSim => [99, 102, 241],
            Self::DesignFonts => [236, 72, 153],
            Self::ArchiveDisk => [230, 126, 34],
            Self::DiskImagesVm => [180, 83, 9],
            Self::ExecutableCode => [130, 145, 165],
            Self::DatabaseMail => [168, 85, 247],
            Self::TempBackup => [163, 168, 50],
            Self::Other => [120, 130, 142],
        }
    }

    /// Classify a lowercase extension (without leading dot) into a `FileCategory`.
    pub fn from_extension(ext_lower: &str) -> Self {
        if ext_lower.is_empty() {
            return Self::Other;
        }
        // Editable design projects & fonts take precedence over generic raster images (e.g. psd/psb)
        if matches!(
            ext_lower,
            "psd" | "psb" | "ai" | "eps" | "xcf" | "indd" | "indt" | "idml" | "qxd" | "cdr"
                | "afdesign" | "afphoto" | "afpub" | "fig" | "sketch" | "xd" | "prproj" | "aep"
                | "drp" | "fcpx" | "veg" | "kdenlive" | "ttf" | "otf" | "woff" | "woff2" | "eot"
                | "fon" | "pfb"
        ) {
            return Self::DesignFonts;
        }
        if is_known_image_ext(ext_lower) || ext_lower == "svg" {
            return Self::Image;
        }
        if is_known_video_ext(ext_lower) {
            return Self::Video;
        }
        match ext_lower {
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "oga" | "m4a" | "wma" | "opus" | "aiff"
            | "aif" | "alac" | "mid" | "midi" | "ac3" | "dts" => Self::Audio,

            "pdf" | "doc" | "docx" | "docm" | "dotx" | "xls" | "xlsx" | "xlsm" | "xlsb" | "ppt"
            | "pptx" | "pptm" | "odt" | "ods" | "odp" | "rtf" | "txt" | "md" | "csv" | "tsv"
            | "epub" | "pages" | "numbers" | "key" | "one" | "vsd" | "vsdx" | "mpp" => {
                Self::Document
            }

            "dwg" | "dxf" | "dwf" | "dwfx" | "dgn" | "rvt" | "rfa" | "rte" | "ifc" | "nwd"
            | "nwc" | "nwf" | "skp" | "skb" | "3ds" | "max" | "fbx" | "obj" | "mtl" | "stl"
            | "ply" | "blend" | "c4d" | "ma" | "mb" | "step" | "stp" | "iges" | "igs" | "sat"
            | "sldprt" | "sldasm" | "slddrw" | "ipt" | "iam" | "catpart" | "catproduct" | "rcp"
            | "rcs" | "imx" | "dae" | "d5mesh" | "tm" | "ls12" | "lum" | "glb" | "gltf" | "usd"
            | "usdz" | "3dm" => Self::CadBim3d,

            "shp" | "shx" | "dbf" | "prj" | "cpg" | "sbn" | "sbx" | "gpkg" | "ecw" | "sid"
            | "adf" | "dem" | "asc" | "grd" | "tfw" | "jgw" | "pgw" | "ovr" | "kml" | "kmz"
            | "gpx" | "geojson" | "qgs" | "qgz" | "mxd" | "aprx" | "gdb" | "mbtiles" | "osm"
            | "las" | "laz" | "e57" | "tin" | "xyz" => Self::GisMapping,

            "res" | "hdf" | "hdf5" | "nc" | "netcdf" | "des" | "ed3" | "tcq" | "bc3" | "pzh"
            | "mat" | "vtk" | "vtu" | "msh" | "cas" | "odb" | "rst" | "s2k" | "edb" | "inp"
            | "dat" | "parquet" | "avro" | "orc" => Self::EngineeringSim,

            "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "lz4" | "cab" => {
                Self::ArchiveDisk
            }

            "iso" | "img" | "vhd" | "vhdx" | "avhdx" | "vmdk" | "vdi" | "qcow2" | "ova" | "ovf"
            | "wim" | "esd" | "dmg" | "vmem" | "vmsn" | "nvram" => Self::DiskImagesVm,

            "exe" | "dll" | "sys" | "msi" | "msp" | "msix" | "appx" | "bat" | "cmd" | "ps1"
            | "psm1" | "vbs" | "wsf" | "sh" | "py" | "rs" | "c" | "cpp" | "h" | "hpp" | "cs"
            | "java" | "jar" | "js" | "ts" | "tsx" | "jsx" | "json" | "xml" | "yaml" | "yml"
            | "toml" | "ini" | "cfg" | "conf" | "reg" | "inf" | "html" | "htm" | "css" | "php"
            | "go" | "rb" | "pdb" | "lib" | "obj_bin" | "so" | "dylib" => Self::ExecutableCode,

            "sql" | "sqlite" | "sqlite3" | "db" | "db3" | "mdb" | "accdb" | "mdf" | "ldf"
            | "ndf" | "pst" | "ost" | "eml" | "msg" | "mbox" => Self::DatabaseMail,

            "tmp" | "temp" | "bak" | "bkp" | "backup" | "prestobackup" | "old" | "orig" | "sv$"
            | "ac$" | "swp" | "swo" | "part" | "crdownload" | "download" | "cache" | "chk"
            | "dmp" | "mdmp" | "log" | "evtx" | "etl" | "lck" | "lock" => Self::TempBackup,

            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_category_classification() {
        assert_eq!(FileCategory::from_extension("cr2"), FileCategory::Image);
        assert_eq!(FileCategory::from_extension("mov"), FileCategory::Video);
        assert_eq!(FileCategory::from_extension("flac"), FileCategory::Audio);
        assert_eq!(FileCategory::from_extension("xlsx"), FileCategory::Document);
        assert_eq!(FileCategory::from_extension("dwg"), FileCategory::CadBim3d);
        assert_eq!(FileCategory::from_extension("rvt"), FileCategory::CadBim3d);
        assert_eq!(FileCategory::from_extension("imx"), FileCategory::CadBim3d);
        assert_eq!(FileCategory::from_extension("d5mesh"), FileCategory::CadBim3d);
        assert_eq!(FileCategory::from_extension("gpkg"), FileCategory::GisMapping);
        assert_eq!(FileCategory::from_extension("ecw"), FileCategory::GisMapping);
        assert_eq!(FileCategory::from_extension("res"), FileCategory::EngineeringSim);
        assert_eq!(FileCategory::from_extension("hdf"), FileCategory::EngineeringSim);
        assert_eq!(FileCategory::from_extension("psd"), FileCategory::DesignFonts);
        assert_eq!(FileCategory::from_extension("ttf"), FileCategory::DesignFonts);
        assert_eq!(FileCategory::from_extension("zip"), FileCategory::ArchiveDisk);
        assert_eq!(FileCategory::from_extension("vhdx"), FileCategory::DiskImagesVm);
        assert_eq!(FileCategory::from_extension("ps1"), FileCategory::ExecutableCode);
        assert_eq!(FileCategory::from_extension("pst"), FileCategory::DatabaseMail);
        assert_eq!(FileCategory::from_extension("bak"), FileCategory::TempBackup);
        assert_eq!(
            FileCategory::from_extension("prestobackup"),
            FileCategory::TempBackup
        );
        assert_eq!(FileCategory::from_extension("xyz_unknown"), FileCategory::Other);
    }
}
