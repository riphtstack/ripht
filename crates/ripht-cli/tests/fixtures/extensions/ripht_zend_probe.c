/* A Zend extension: PHP lists it once its startup ran. */
#include "php.h"
#include "zend_extensions.h"

static int ripht_zend_probe_startup(zend_extension *extension)
{
    (void) extension;
    return SUCCESS;
}

zend_extension zend_extension_entry = {
    "Ripht Zend Probe",
    "1.0",
    "Ripht",
    "",
    "",
    ripht_zend_probe_startup,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    STANDARD_ZEND_EXTENSION_PROPERTIES
};

zend_extension_version_info extension_version_info = {
    ZEND_EXTENSION_API_NO,
    ZEND_EXTENSION_BUILD_ID
};
